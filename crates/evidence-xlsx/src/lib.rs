//! Read a list from an existing SpreadsheetML workbook and update its page column in place.
//! All paths below refer to parts inside the ZIP package, never to the host filesystem.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod sheet;

use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read, Write};

use roxmltree::{Document, Node, ParsingOptions};
use serde::Serialize;
use thiserror::Error;
use zip::result::ZipError;
use zip::{ZipArchive, ZipWriter};

const MAX_ARCHIVE: usize = 128 * 1024 * 1024;
const MAX_PART: u64 = 24 * 1024 * 1024;
const MAX_XML_TOTAL: u64 = 128 * 1024 * 1024;
const MAX_PARTS: usize = 16_384;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct EvidenceRow {
    /// One-based row in the original worksheet; duplicate names remain distinct.
    pub row_id: u32,
    pub serial: String,
    pub name: String,
    pub pages: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct EvidenceList {
    pub sheet_name: String,
    pub rows: Vec<EvidenceRow>,
    #[serde(skip)]
    sheet_part: String,
    #[serde(skip)]
    page_column: u32,
}

#[derive(Debug, Error)]
pub enum XlsxError {
    #[error("Excel 文件格式错误：{0}")]
    Format(String),
    #[error("无法读写 Excel 压缩包：{0}")]
    Archive(#[from] ZipError),
    #[error("无法读写 Excel 数据：{0}")]
    Io(#[from] std::io::Error),
    #[error("Excel XML 错误：{0}")]
    Xml(#[from] roxmltree::Error),
}

type Result<T> = std::result::Result<T, XlsxError>;
type Archive<'a> = ZipArchive<Cursor<&'a [u8]>>;

fn invalid(message: impl Into<String>) -> XlsxError {
    XlsxError::Format(message.into())
}

fn open(bytes: &[u8]) -> Result<Archive<'_>> {
    if bytes.len() > MAX_ARCHIVE {
        return Err(invalid("工作簿超过 128 MiB，请拆分后导入"));
    }
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    if archive.len() > MAX_PARTS {
        return Err(invalid("工作簿包含过多部件，请拆分后导入"));
    }
    if archive.has_overlapping_entries()? {
        return Err(invalid("工作簿含有重叠的压缩部件，请在 Excel 中另存后导入"));
    }
    Ok(archive)
}

fn xml_part(archive: &mut Archive<'_>, name: &str, budget: &mut u64) -> Result<String> {
    let file = archive.by_name(name)?;
    let limit = MAX_PART.min(*budget);
    if file.size() > limit {
        return Err(invalid("工作表或共享文本过大，请拆分工作簿后导入"));
    }
    let mut data = String::new();
    file.take(limit.saturating_add(1)).read_to_string(&mut data)?;
    if data.len() as u64 > limit {
        return Err(invalid("工作表或共享文本过大，请拆分工作簿后导入"));
    }
    *budget = budget.saturating_sub(data.len() as u64);
    Ok(data)
}

fn parse(xml: &str) -> Result<Document<'_>> {
    Ok(Document::parse_with_options(xml, ParsingOptions { allow_dtd: false, nodes_limit: 500_000 })?)
}

fn elements<'a, 'input>(parent: Node<'a, 'input>, name: &'static str) -> impl Iterator<Item = Node<'a, 'input>> {
    parent.children().filter(move |n| n.is_element() && n.tag_name().name() == name && n.tag_name().namespace() == parent.tag_name().namespace())
}

fn string_value(container: Node<'_, '_>) -> String {
    // Rich runs are concatenated, but phonetic guides (rPh) are not part of the cell value.
    let mut text = String::new();
    for node in container.children().filter(|n| n.is_element() && n.tag_name().namespace() == container.tag_name().namespace()) {
        if node.tag_name().name() == "t" {
            text.push_str(node.text().unwrap_or_default());
        } else if node.tag_name().name() == "r" {
            for t in elements(node, "t") {
                text.push_str(t.text().unwrap_or_default());
            }
        }
    }
    text
}

/// Resolve internal OPC relationship targets without following URLs or opening any external files.
fn resolve(source: &str, target: &str) -> Result<String> {
    let mut segments: Vec<_> = Vec::new();
    if !target.starts_with('/')
        && let Some((parent, _)) = source.rsplit_once('/')
    {
        segments.extend(parent.split('/'));
    }
    for segment in target.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop().ok_or_else(|| invalid("工作簿中的部件路径无效"))?;
            }
            s if s.contains(['\\', '#', '?', ':']) => return Err(invalid("工作簿中的部件路径无效")),
            s => segments.push(s),
        }
    }
    Ok(segments.join("/"))
}

struct Relationship {
    kind: String,
    target: String,
}

fn relationships(archive: &mut Archive<'_>, source: &str, budget: &mut u64) -> Result<HashMap<String, Relationship>> {
    let (parent, name) = source.rsplit_once('/').map_or(("", source), |(p, n)| (p, n));
    let part = if parent.is_empty() { format!("_rels/{name}.rels") } else { format!("{parent}/_rels/{name}.rels") };
    let xml = xml_part(archive, &part, budget)?;
    let doc = parse(&xml)?;
    let mut result = HashMap::new();
    for rel in elements(doc.root_element(), "Relationship") {
        let (Some(id), Some(kind), Some(target)) = (rel.attribute("Id"), rel.attribute("Type"), rel.attribute("Target")) else { continue };
        if rel.attribute("TargetMode") == Some("External") {
            continue;
        }
        let kind = kind.rsplit('/').next().unwrap_or_default();
        if matches!(kind, "officeDocument" | "worksheet" | "sharedStrings") {
            result.insert(id.to_owned(), Relationship { kind: kind.to_owned(), target: resolve(source, target)? });
        }
    }
    Ok(result)
}

/// Find the list by its headers. When several visible sheets qualify, use Excel's active sheet.
pub fn read_workbook(bytes: &[u8]) -> Result<EvidenceList> {
    let mut archive = open(bytes)?;
    let mut budget = MAX_XML_TOTAL;
    let root = relationships(&mut archive, "", &mut budget)?;
    let workbook = root.values().find(|r| r.kind == "officeDocument").ok_or_else(|| invalid("没有找到工作簿部件"))?;
    let rels = relationships(&mut archive, &workbook.target, &mut budget)?;
    let shared = if let Some(rel) = rels.values().find(|r| r.kind == "sharedStrings") {
        let xml = xml_part(&mut archive, &rel.target, &mut budget)?;
        let doc = parse(&xml)?;
        elements(doc.root_element(), "si").map(string_value).collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let xml = xml_part(&mut archive, &workbook.target, &mut budget)?;
    let doc = parse(&xml)?;
    let root = doc.root_element();
    let active: usize = elements(root, "bookViews")
        .flat_map(|v| elements(v, "workbookView"))
        .next()
        .and_then(|v| v.attribute("activeTab").and_then(|s| s.parse().ok()))
        .unwrap_or(0);
    let mut candidate = None;
    let mut ambiguous = false;
    // Look at the active sheet first, so an unrelated large tab cannot prevent its import.
    let sheets: Vec<_> = elements(root, "sheets").flat_map(|s| elements(s, "sheet")).enumerate().collect();
    for (index, tab) in sheets.iter().filter(|(i, _)| *i == active).chain(sheets.iter().filter(|(i, _)| *i != active)) {
        if matches!(tab.attribute("state"), Some("hidden" | "veryHidden")) {
            continue;
        }
        let Some(id) = tab.attributes().find(|a| a.name() == "id" && a.namespace().is_some()).map(|a| a.value()) else { continue };
        let Some(rel) = rels.get(id).filter(|rel| rel.kind == "worksheet") else { continue };
        let xml = xml_part(&mut archive, &rel.target, &mut budget)?;
        if let Some((page_column, rows)) = sheet::read(&xml, &shared)? {
            let list =
                EvidenceList { sheet_name: tab.attribute("name").unwrap_or_default().to_owned(), rows, sheet_part: rel.target.clone(), page_column };
            if *index == active {
                return Ok(list);
            }
            ambiguous |= candidate.is_some();
            candidate = Some(list);
        }
    }
    if ambiguous {
        return Err(invalid("多个工作表符合证据清单格式，请在 Excel 中选中要使用的工作表，保存后再导入"));
    }
    candidate.ok_or_else(|| invalid("未找到含序号、证据名称、页码表头和证据行的工作表"))
}

/// Write provided page ranges to the same template. Unmentioned rows and unrelated ZIP parts
/// are preserved. Empty strings clear a previous range. The source bytes are never modified.
pub fn update_workbook(bytes: &[u8], list: &EvidenceList, ranges: &BTreeMap<u32, String>) -> Result<Vec<u8>> {
    if read_workbook(bytes)? != *list {
        return Err(invalid("工作表或证据行已改变，请重新导入清单"));
    }
    let mut archive = open(bytes)?;
    let mut budget = MAX_PART;
    let xml = xml_part(&mut archive, &list.sheet_part, &mut budget)?;
    let new_xml = sheet::update(&xml, list, ranges)?;
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    writer.set_raw_comment(archive.comment().into())?;
    for i in 0..archive.len() {
        let source = archive.by_index_raw(i)?;
        if source.name_raw() == list.sheet_part.as_bytes() {
            writer.start_file(&list.sheet_part, source.options())?;
            writer.write_all(new_xml.as_bytes())?;
        } else {
            writer.raw_copy_file(source)?;
        }
    }
    Ok(writer.finish()?.into_inner())
}

#[cfg(test)]
mod tests;
