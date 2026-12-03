//! Evidence bundles share the editor's ordinary page tree and history. Page membership is
//! attached to each page in the working copy; final folios are drawn only on an export copy.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use pdfcraft_cos::{Document as Cos, Object, PdfString};
pub use pdfcraft_evidence_xlsx::*;

use crate::{DocId, EditCtx, EditError, Session, guard, open_source};

mod matching;
pub use matching::{match_file, match_files, roles_from_starts, suggest_merged};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PageRole {
    Row(u32),
    Divider,
    Unassigned,
}

impl From<u32> for PageRole {
    fn from(id: u32) -> Self {
        Self::Row(id)
    }
}

const SCOPE: &[u8] = b"PdfCraftEvidenceScope";
const ROLE: &[u8] = b"PdfCraftEvidenceRole";

fn invalid(msg: impl Into<String>) -> EditError {
    EditError::Invalid(msg.into())
}

fn scope(doc: &Cos) -> Option<PdfString> {
    let root = doc.get(doc.root()?);
    root.as_dict()?.get(SCOPE)?.as_string().filter(|s| s.bytes.len() == 32).cloned()
}

fn pdf_role(doc: &Cos, page: pdfcraft_cos::ObjRef, scope: Option<&PdfString>) -> PageRole {
    let object = doc.get(page);
    let Some(array) = object.as_dict().and_then(|d| d.get(ROLE)).and_then(Object::as_array) else {
        return PageRole::Unassigned;
    };
    let [token, role] = array.as_slice() else { return PageRole::Unassigned };
    if scope.is_none() || token.as_string().map(|s| &s.bytes) != scope.map(|s| &s.bytes) {
        return PageRole::Unassigned;
    }
    match role.as_int() {
        Some(0) => PageRole::Divider,
        Some(id) => u32::try_from(id).map_or(PageRole::Unassigned, PageRole::Row),
        None => PageRole::Unassigned,
    }
}

fn current_roles(doc: &Cos) -> Result<Vec<PageRole>, EditError> {
    let token = scope(doc);
    Ok(pdfcraft_organize::pages(doc)?.iter().map(|p| pdf_role(doc, p.obj, token.as_ref())).collect())
}

pub fn page_roles(session: &Session, id: DocId) -> Result<Vec<PageRole>, EditError> {
    guard(|| current_roles(session.cos(id)?)).map_err(EditError::Write)?
}

pub(super) fn assign(doc: &mut Cos, assignments: &[(usize, PageRole)], cx: &mut EditCtx) -> Result<(), EditError> {
    let pages = pdfcraft_organize::pages(doc)?;
    let token = match scope(doc) {
        Some(t) => t,
        None => {
            let root = doc.root().ok_or_else(|| invalid("无法读取 PDF 文档目录"))?;
            let token = PdfString::literal(cx.entropy());
            doc.update_dict(root, |d| d.set(SCOPE.to_vec(), Object::String(token.clone()))).map_err(|e| invalid(e.to_string()))?;
            token
        }
    };
    for &(page, role) in assignments {
        let obj = pages.get(page).ok_or(pdfcraft_organize::OrganizeError::NoSuchPage(page))?.obj;
        let value: Option<i64> = match role {
            PageRole::Row(0) => return Err(invalid("Excel 行号从 1 开始")),
            PageRole::Row(row) => Some(i64::from(row)),
            PageRole::Divider => Some(0),
            PageRole::Unassigned => None,
        };
        doc.update_dict(obj, |d| match value {
            Some(n) => d.set(ROLE.to_vec(), Object::Array(vec![Object::String(token.clone()), Object::Int(n)])),
            None => {
                d.remove(ROLE);
            }
        })
        .map_err(|e| invalid(e.to_string()))?;
    }
    Ok(())
}

/// Make an unsaved bundle in sheet order, using the original Combine Files importer. Within
/// an evidence row, the order of files is the caller's reviewed order. The session only gets
/// a new tab after every source, every assignment and the serialized PDF have been checked.
pub fn open_grouped(
    session: &mut Session,
    rows: &[EvidenceRow],
    files: Vec<(impl Into<PageRole>, String, Arc<Vec<u8>>)>,
) -> Result<DocId, EditError> {
    guard(|| {
        if files.is_empty() {
            return Err(invalid("请先添加 PDF 文件"));
        }
        let order: HashMap<_, _> = rows.iter().enumerate().map(|(i, row)| (row.row_id, i)).collect();
        let mut files: Vec<_> = files.into_iter().map(|(role, n, b)| (role.into(), n, b)).collect();
        if files.iter().any(|(role, _, _)| matches!(role, PageRole::Row(id) if !order.contains_key(id))) {
            return Err(invalid("文件对应的证据行不在当前清单中"));
        }
        files.sort_by_key(|(role, _, _)| match role {
            PageRole::Row(id) => order.get(id).copied().unwrap_or(usize::MAX),
            _ => usize::MAX,
        });
        let mut combiner = pdfcraft_organize::Combiner::new();
        let mut assignments = Vec::new();
        for (role, name, bytes) in files {
            let src = open_source(&name, &bytes)?;
            let count = pdfcraft_organize::page_count(&src)?;
            if count == 0 {
                return Err(invalid(format!("文件“{name}”没有页面")));
            }
            let start = assignments.len();
            let end = start.checked_add(count).filter(|n| *n <= 1_000_000).ok_or_else(|| invalid("组卷页数过多"))?;
            combiner.add(&name, &src, None)?;
            assignments.extend((start..end).map(|p| (p, role)));
        }
        let mut doc = combiner.finish()?;
        assign(&mut doc, &assignments, &mut EditCtx::new(session.now(), session.next_id))?;
        let bytes = session.write_new(&doc)?;
        session.open_new("证据组卷.pdf", bytes).map_err(|e| EditError::Reopen(e.to_string()))
    })
    .map_err(EditError::Write)?
}

type ExportedPdf = (Arc<Vec<u8>>, BTreeMap<u32, String>);

/// Compute both outputs from the same snapshot. Ranges count only body pages and list
/// disjoint runs separately. A row with no remaining pages gets an empty string.
pub fn export_pdf(session: &Session, id: DocId, rows: &[EvidenceRow]) -> Result<ExportedPdf, EditError> {
    guard(|| {
        let tab = session.get(id).ok_or(EditError::NoDocument)?;
        tab.check_copying()?;
        if tab.permissions().is_some_and(|p| !p.modify()) {
            return Err(EditError::NotPermitted("adding page numbers"));
        }
        if tab.is_signed() {
            return Err(EditError::SignedRewrite("添加证据册页码".into()));
        }
        let mut doc = session.cos(id)?.clone();
        let roles = current_roles(&doc)?;
        let (numbers, ranges) = paginate(&roles, rows)?;
        pdfcraft_edit::number_evidence_pages(&mut doc, &numbers)?;
        for page in pdfcraft_organize::pages(&doc)? {
            doc.update_dict(page.obj, |d| {
                d.remove(ROLE);
            })
            .map_err(|e| invalid(e.to_string()))?;
        }
        let root = doc.root().ok_or_else(|| invalid("无法读取 PDF 文档目录"))?;
        doc.update_dict(root, |d| {
            d.remove(SCOPE);
        })
        .map_err(|e| invalid(e.to_string()))?;
        Ok((session.write_new(&doc)?, ranges))
    })
    .map_err(EditError::Write)?
}

fn range_text(start: usize, end: usize) -> String {
    if start == end { start.to_string() } else { format!("{start}-{end}") }
}

type Pagination = (Vec<Option<usize>>, BTreeMap<u32, String>);

fn paginate(roles: &[PageRole], rows: &[EvidenceRow]) -> Result<Pagination, EditError> {
    let valid: HashSet<_> = rows.iter().map(|r| r.row_id).collect();
    let mut spans: BTreeMap<u32, Vec<(usize, usize)>> = BTreeMap::new();
    let mut numbers = Vec::with_capacity(roles.len());
    let mut folio = 0usize;
    for (index, &role) in roles.iter().enumerate() {
        let number = match role {
            PageRole::Divider => None,
            PageRole::Unassigned => return Err(invalid(format!("物理第 {} 页尚未分配。请指定证据或标为分隔页。", index.saturating_add(1)))),
            PageRole::Row(id) => {
                if !valid.contains(&id) {
                    return Err(invalid(format!("物理第 {} 页关联的行不在当前清单中", index.saturating_add(1))));
                }
                folio = folio.saturating_add(1);
                let runs = spans.entry(id).or_default();
                if let Some((_, end)) = runs.last_mut().filter(|(_, end)| end.checked_add(1) == Some(folio)) {
                    *end = folio;
                } else {
                    runs.push((folio, folio));
                }
                Some(folio)
            }
        };
        numbers.push(number);
    }
    if folio == 0 {
        return Err(invalid("请至少指定一页证据正文"));
    }
    let formatted = rows
        .iter()
        .map(|r| {
            let text = spans.get(&r.row_id).into_iter().flatten().map(|&(a, b)| range_text(a, b)).collect::<Vec<_>>().join("、");
            (r.row_id, text)
        })
        .collect();
    Ok((numbers, formatted))
}

#[cfg(test)]
mod tests;
