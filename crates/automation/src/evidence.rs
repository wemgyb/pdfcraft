//! Headless entry points for reviewing matches, confirming page ownership and exporting a pair.

use std::path::Path;
use std::sync::Arc;

use pdfcraft_engine::evidence::{self, EvidenceList, PageRole, read_workbook, update_workbook};
use pdfcraft_engine::{DocId, Edit};
use pdfcraft_platform::evidence_output::{LIST_NAME, PDF_NAME, write_bundle};
use serde_json::{Value, json};

use crate::{Args, Automation, Result, ToolError, failed};

pub(super) struct Workbook {
    bytes: Vec<u8>,
    list: EvidenceList,
}

fn role_value(role: PageRole) -> Value {
    match role {
        PageRole::Row(row) => json!(row),
        PageRole::Divider => json!("divider"),
        PageRole::Unassigned => Value::Null,
    }
}

impl Automation {
    fn evidence_workbook(&self, args: &Args) -> Result<Workbook> {
        let path = self.resolve(args.str("workbook")?, false)?;
        let bytes = std::fs::read(&path).map_err(|e| failed(format!("{}: {e}", path.display())))?;
        let list = read_workbook(&bytes).map_err(failed)?;
        Ok(Workbook { bytes, list })
    }

    pub(super) fn evidence_inspect(&self, args: &Args) -> Result<Value> {
        let book = self.evidence_workbook(args)?;
        let rows = &book.list.rows;
        let mut result = json!({"sheet": book.list.sheet_name, "rows": rows.iter().map(|r|
            json!({"row":r.row_id, "serial":r.serial, "name":r.name, "pages":r.pages})).collect::<Vec<_>>()});
        if args.get("names").is_some() {
            let names: Vec<_> = args.strs("names")?.into_iter().map(String::from).collect();
            result["matches"] = json!(evidence::match_files(rows, &names));
        }
        if args.get("doc").is_some() {
            let doc = self.doc(args)?;
            let suggestion = evidence::suggest_merged(&self.session, doc.id, rows)?;
            result["suggestion"] = suggestion
                .map_or(Value::Null, |(source, roles)| json!({"source":source, "roles":roles.into_iter().map(role_value).collect::<Vec<_>>()}));
        }
        Ok(result)
    }

    pub(super) fn evidence_create(&mut self, args: &Args) -> Result<Value> {
        let book = self.evidence_workbook(args)?;
        let id = if let Some(merged) = args.opt_str("merged")? {
            if args.get("paths").is_some() || args.get("row_ids").is_some() {
                return Err(ToolError::InvalidArgs("supply merged or paths with row_ids".into()));
            }
            let path = self.resolve(merged, false)?;
            let bytes = std::fs::read(&path).map_err(|e| failed(format!("{}: {e}", path.display())))?;
            self.session.open_new("证据册", Arc::new(bytes)).map_err(failed)?
        } else {
            let paths = args.strs("paths")?;
            let row_ids = args.ints("row_ids")?;
            if paths.is_empty() || paths.len() != row_ids.len() {
                return Err(ToolError::InvalidArgs("supply one confirmed row_id per input PDF".into()));
            }
            let mut files = Vec::with_capacity(paths.len());
            for (path, row) in paths.into_iter().zip(row_ids) {
                let row = u32::try_from(row).map_err(|_| Args::wrong("row_ids", "worksheet row numbers"))?;
                let resolved = self.resolve(path, false)?;
                let name = Path::new(path).file_name().unwrap_or_default().to_string_lossy().into_owned();
                let bytes = std::fs::read(&resolved).map_err(|e| failed(format!("{}: {e}", resolved.display())))?;
                files.push((row, name, Arc::new(bytes)));
            }
            evidence::open_grouped(&mut self.session, &book.list.rows, files)?
        };
        self.evidence_books.insert(id, book);
        self.evidence_state(id)
    }

    pub(super) fn evidence_state(&self, id: DocId) -> Result<Value> {
        let book = self.evidence_books.get(&id).ok_or_else(|| failed("open a bundle with evidence_create first"))?;
        let roles = evidence::page_roles(&self.session, id)?;
        Ok(json!({"doc":id.0,"sheet":book.list.sheet_name, "roles":roles.into_iter().map(role_value).collect::<Vec<_>>()}))
    }

    pub(super) fn evidence_set_pages(&mut self, args: &Args) -> Result<Value> {
        let doc = self.doc(args)?;
        let id = doc.id;
        let count = doc.info.pages.len();
        let book = self.evidence_books.get(&id).ok_or_else(|| failed("open a bundle with evidence_create first"))?;
        let values = args.get("roles").and_then(Value::as_array).ok_or_else(|| Args::wrong("roles", "an array"))?;
        if values.len() != count {
            return Err(ToolError::InvalidArgs(format!("roles must describe all {count} physical pages")));
        }
        let valid: std::collections::HashSet<_> = book.list.rows.iter().map(|r| r.row_id).collect();
        let mut assignments = Vec::with_capacity(count);
        for (index, value) in values.iter().enumerate() {
            let role = match value {
                Value::Null => PageRole::Unassigned,
                Value::String(s) if s == "divider" => PageRole::Divider,
                _ => {
                    let row = value.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|r| valid.contains(r));
                    PageRole::Row(row.ok_or_else(|| ToolError::InvalidArgs(format!("invalid worksheet row or role on page {}", index + 1)))?)
                }
            };
            assignments.push((index, role));
        }
        self.session.apply(id, Edit::SetEvidenceRoles { assignments })?;
        self.evidence_state(id)
    }

    pub(super) fn evidence_export(&self, args: &Args) -> Result<Value> {
        let id = self.doc(args)?.id;
        let book = self.evidence_books.get(&id).ok_or_else(|| failed("open a bundle with evidence_create first"))?;
        let parent = self.resolve(args.str("out_dir")?, true)?;
        let (pdf, ranges) = evidence::export_pdf(&self.session, id, &book.list.rows)?;
        let xlsx = update_workbook(&book.bytes, &book.list, &ranges).map_err(failed)?;
        let dir = write_bundle(&parent, &pdf, &xlsx).map_err(failed)?;
        Ok(json!({"directory":dir,"pdf":dir.join(PDF_NAME),"workbook":dir.join(LIST_NAME),"ranges":ranges}))
    }
}
