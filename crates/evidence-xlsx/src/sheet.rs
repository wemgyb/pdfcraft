use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use roxmltree::Node;

use crate::{EvidenceList, EvidenceRow, Result, elements, invalid, parse, string_value};

fn address(reference: &str) -> Option<(u32, u32)> {
    let split = reference.find(|c: char| !c.is_ascii_uppercase())?;
    let (col, row) = reference.split_at(split);
    let column = col.bytes().try_fold(0u32, |n, b| n.checked_mul(26)?.checked_add(u32::from(b - b'A') + 1))?;
    let row = row.parse().ok()?;
    ((1..=16_384).contains(&column) && (1..=1_048_576).contains(&row)).then_some((column, row))
}

fn column_name(mut column: u32) -> String {
    let mut letters = Vec::new();
    while column > 0 {
        column -= 1;
        letters.push(char::from(b'A' + (column % 26) as u8));
        column /= 26;
    }
    letters.into_iter().rev().collect()
}

fn value<'a>(cell: Node<'a, '_>, shared: &'a [String]) -> Result<Cow<'a, str>> {
    let raw = elements(cell, "v").next().and_then(|v| v.text()).unwrap_or_default();
    match cell.attribute("t") {
        Some("s") if !raw.is_empty() => raw
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|i| shared.get(i))
            .map(|s| Cow::Borrowed(s.as_str()))
            .ok_or_else(|| invalid("工作表含无效的共享字符串索引")),
        Some("inlineStr") => Ok(Cow::Owned(elements(cell, "is").next().map(string_value).unwrap_or_default())),
        _ => Ok(Cow::Borrowed(raw)),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Column {
    Serial,
    Name,
    Pages,
}

fn header(text: &str) -> Option<Column> {
    if text.len() > 128 {
        return None;
    }
    let clean: String = text.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect();
    match clean.as_str() {
        "序号" | "证据序号" | "编号" | "证据编号" | "no." | "no" | "number" | "serial" => Some(Column::Serial),
        "证据名称" | "证据材料名称" | "材料名称" | "证据材料" | "证据名" | "证据项目" | "名称" | "evidencename" | "evidence" => {
            Some(Column::Name)
        }
        "页码" | "证据页码" | "正文页码" | "起止页码" | "页码范围" | "所在页码" | "页码（页）" | "页码(页)" | "pages" | "pagerange" => {
            Some(Column::Pages)
        }
        _ => None,
    }
}

fn sheet_rows<'a, 'i>(root: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    elements(root, "sheetData").flat_map(|data| elements(data, "row"))
}

fn cell_addresses<'a, 'i>(row: Node<'a, 'i>) -> impl Iterator<Item = (u32, u32, Node<'a, 'i>)> {
    elements(row, "c").filter_map(|c| {
        let (col, id) = address(c.attribute("r")?)?;
        Some((col, id, c))
    })
}

pub(crate) fn read(xml: &str, shared: &[String]) -> Result<Option<(u32, Vec<EvidenceRow>)>> {
    let doc = parse(xml)?;
    let root = doc.root_element();
    let mut columns = None;
    let mut rows = Vec::new();
    let mut total = 0usize;
    for row in sheet_rows(root) {
        let Some((serial_col, name_col, page_col)) = columns else {
            let (mut serial, mut name, mut pages) = (Vec::new(), Vec::new(), Vec::new());
            for (col, _, c) in cell_addresses(row) {
                match header(&value(c, shared)?) {
                    Some(Column::Serial) => serial.push(col),
                    Some(Column::Name) => name.push(col),
                    Some(Column::Pages) => pages.push(col),
                    None => {}
                }
            }
            if let ([s], [n], [p]) = (serial.as_slice(), name.as_slice(), pages.as_slice()) {
                columns = Some((*s, *n, *p));
            } else if !serial.is_empty() && !name.is_empty() && !pages.is_empty() {
                return Err(invalid("序号、证据名称或页码表头重复，请明确相应列后再导入"));
            }
            continue;
        };
        let (mut serial, mut name, mut pages) = (Cow::Borrowed(""), Cow::Borrowed(""), Cow::Borrowed(""));
        let mut row_id = None;
        for (col, id, c) in cell_addresses(row) {
            if col == serial_col {
                serial = value(c, shared)?;
                row_id = Some(id);
            } else if col == name_col {
                name = value(c, shared)?;
            } else if col == page_col {
                pages = value(c, shared)?;
            }
        }
        let Some(row_id) = row_id else { continue };
        let (serial, name) = (serial.trim(), name.trim());
        if serial.is_empty() || name.is_empty() || matches!(serial, "合计" | "总计" | "小计" | "备注" | "说明") {
            continue;
        }
        if header(serial) == Some(Column::Serial) && header(name) == Some(Column::Name) {
            continue;
        }
        if rows.last().is_some_and(|prev: &EvidenceRow| prev.row_id >= row_id) {
            return Err(invalid("证据行号重复或乱序，请在 Excel 中重新保存工作表"));
        }
        total = total.saturating_add(serial.len()).saturating_add(name.len()).saturating_add(pages.len());
        if total > 24 * 1024 * 1024 {
            return Err(invalid("证据行的文本过多，请拆分工作簿后导入"));
        }
        rows.push(EvidenceRow { row_id, serial: serial.to_owned(), name: name.to_owned(), pages: pages.trim().to_owned() });
    }
    let Some((_, _, col)) = columns.filter(|_| !rows.is_empty()) else { return Ok(None) };
    validate_merges(root, &rows, col)?;
    Ok(Some((col, rows)))
}

// A merged page cell can serve one evidence row. If several evidence rows share it, Excel
// cannot display separate ranges there; never write invisible values into covered cells.
fn validate_merges(root: Node<'_, '_>, rows: &[EvidenceRow], page_col: u32) -> Result<()> {
    for merge in elements(root, "mergeCells").flat_map(|e| elements(e, "mergeCell")) {
        let Some(reference) = merge.attribute("ref") else { continue };
        let Some((from, to)) = reference.split_once(':') else { continue };
        let (Some((left, top)), Some((right, bottom))) = (address(from), address(to)) else { continue };
        if (left..=right).contains(&page_col) {
            let first = rows.partition_point(|e| e.row_id < top);
            if rows.get(first..).unwrap_or_default().iter().take_while(|e| e.row_id <= bottom).any(|e| page_col != left || e.row_id != top) {
                return Err(invalid(format!("页码单元格 {reference} 合并到了其他位置，请拆分相应单元格后再导入")));
            }
        }
    }
    Ok(())
}

fn fragment(xml: &str, range: Range<usize>) -> Result<&str> {
    xml.get(range).ok_or_else(|| invalid("无法定位原工作表的 XML 单元格"))
}

fn prefix<'a>(xml: &'a str, node: Node<'_, '_>) -> Result<&'a str> {
    let raw = fragment(xml, node.range())?;
    let qname = raw.trim_start_matches('<').split(|c: char| c.is_whitespace() || matches!(c, '/' | '>')).next().unwrap_or_default();
    Ok(qname.rfind(':').and_then(|i| qname.get(..=i)).unwrap_or_default())
}

fn inline(prefix: &str, text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let escaped = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!("<{prefix}is><{prefix}t>{escaped}</{prefix}t></{prefix}is>")
}

fn opening_end(raw: &str) -> Result<usize> {
    let mut quote = None;
    for (i, b) in raw.bytes().enumerate() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if matches!(b, b'\'' | b'"') {
            quote = Some(b);
        } else if b == b'>' {
            return Ok(i);
        }
    }
    Err(invalid("无法定位单元格开始标签"))
}

fn replace_cell(xml: &str, cell: Node<'_, '_>, text: &str) -> Result<String> {
    if elements(cell, "f").any(|f| matches!(f.attribute("t"), Some("shared" | "array" | "dataTable"))) {
        return Err(invalid("页码单元格包含多单元格公式，请先将该页码列转换为值"));
    }
    let p = prefix(xml, cell)?;
    let span = cell.range();
    let raw = fragment(xml, span.clone())?;
    let end = opening_end(raw)?;
    let open = fragment(raw, 0..end)?.trim_end();
    let singleton = open.ends_with('/');
    let mut start = open.trim_end_matches('/').to_owned();
    if let Some(t) = cell.attributes().find(|a| a.name() == "t" && a.namespace().is_none()) {
        let r = t.range();
        let start_in_cell = r.start.saturating_sub(span.start);
        let end_in_cell = r.end.saturating_sub(span.start);
        fragment(&start, start_in_cell..end_in_cell)?;
        start.replace_range(start_in_cell..end_in_cell, "");
    }
    if !text.is_empty() {
        start.push_str(" t=\"inlineStr\"");
    }
    start.push('>');
    start.push_str(&inline(p, text));
    if !singleton {
        let mut next = end.saturating_add(1);
        for node in cell
            .children()
            .filter(|n| n.is_element() && n.tag_name().namespace() == cell.tag_name().namespace() && matches!(n.tag_name().name(), "f" | "v" | "is"))
        {
            let r = node.range();
            start.push_str(fragment(raw, next..r.start.saturating_sub(span.start))?);
            next = r.end.saturating_sub(span.start);
        }
        let close = raw.rfind("</").ok_or_else(|| invalid("无法定位单元格结束标签"))?;
        start.push_str(fragment(raw, next..close)?);
    }
    start.push_str(&format!("</{p}c>"));
    Ok(start)
}

pub(crate) fn update(xml: &str, list: &EvidenceList, ranges: &BTreeMap<u32, String>) -> Result<String> {
    let known: BTreeSet<_> = list.rows.iter().map(|r| r.row_id).collect();
    let mut total = 0usize;
    for (&id, pages) in ranges {
        total = total.saturating_add(pages.len());
        if total > 24 * 1024 * 1024 {
            return Err(invalid("页码文本过长，请拆分工作簿后导出"));
        }
        if !known.contains(&id) {
            return Err(invalid(format!("第 {id} 行没有对应的证据")));
        }
        if pages.len() > 32_767 || pages.chars().any(|c| c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}')) {
            return Err(invalid(format!("第 {id} 行页码范围过长或含无效字符")));
        }
    }
    let doc = parse(xml)?;
    let mut out = String::with_capacity(xml.len());
    let mut cursor = 0;
    let mut processed = 0;
    for row in sheet_rows(doc.root_element()) {
        let Some(id) = row.attribute("r").and_then(|v| v.parse().ok()).or_else(|| cell_addresses(row).next().map(|(_, id, _)| id)) else { continue };
        let Some(text) = ranges.get(&id) else { continue };
        processed += 1;
        let (range, replacement) = if let Some((_, _, cell)) = cell_addresses(row).find(|(col, _, _)| *col == list.page_column) {
            (cell.range(), replace_cell(xml, cell, text)?)
        } else if text.is_empty() {
            continue;
        } else {
            let p = prefix(xml, row)?;
            let at = if let Some((_, _, next)) = cell_addresses(row).find(|(col, _, _)| *col > list.page_column) {
                next.range().start
            } else if let Some(ext) = elements(row, "extLst").next() {
                ext.range().start
            } else {
                row.range().start + fragment(xml, row.range())?.rfind("</").ok_or_else(|| invalid("无法定位证据行结束标签"))?
            };
            let reference = format!("{}{id}", column_name(list.page_column));
            (at..at, format!("<{p}c r=\"{reference}\" t=\"inlineStr\">{}</{p}c>", inline(p, text)))
        };
        out.push_str(fragment(xml, cursor..range.start)?);
        out.push_str(&replacement);
        cursor = range.end;
    }
    if processed != ranges.len() {
        return Err(invalid("未能定位全部证据行，请检查原始清单"));
    }
    out.push_str(fragment(xml, cursor..xml.len())?);
    Ok(out)
}
