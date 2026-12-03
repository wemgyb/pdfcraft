//! Evidence-list import and review. The ordinary Organize grid owns the editable PDF:
//! the engine records ownership on its pages, alongside the normal undoable edits.
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::RichText;
use pdfcraft_engine::evidence::{self, EvidenceList, EvidenceRow, PageRole};
use pdfcraft_engine::{DocId, Edit};

use crate::pickers::Ask;
use crate::{Dialog, DocView, PdfCraftApp, theme, widgets};

struct Template {
    name: String,
    bytes: Vec<u8>,
    list: EvidenceList,
}

struct Source {
    path: PathBuf,
    name: String,
    bytes: Arc<Vec<u8>>,
    pages: usize,
    suggested: Option<u32>,
    // None follows the filename match. An explicit Unassigned keeps the file for later review.
    chosen: Option<PageRole>,
}

impl Source {
    fn role(&self) -> Option<PageRole> {
        self.chosen.or(self.suggested.map(PageRole::Row))
    }
}

#[derive(Default)]
pub(crate) struct ImportDraft {
    template: Option<Template>,
    files: Vec<Source>,
    merged: bool,
    error: String,
}

fn row_name(row: &EvidenceRow) -> String {
    format!("{}　{}", row.serial, row.name)
}

impl ImportDraft {
    fn match_names(&mut self) {
        let Some(template) = &self.template else { return };
        let names: Vec<_> = self.files.iter().map(|f| f.name.clone()).collect();
        for (file, found) in self.files.iter_mut().zip(evidence::match_files(&template.list.rows, &names)) {
            file.suggested = found;
        }
    }

    fn import(&mut self, session: &pdfcraft_engine::Session, paths: &[PathBuf]) -> Result<(), String> {
        let mut template = None;
        let mut sources = Vec::new();
        for path in paths {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or_default();
            if !ext.eq_ignore_ascii_case("pdf") && !ext.eq_ignore_ascii_case("xlsx") {
                return Err(format!("「{name}」格式不支持。请选择 .xlsx 清单或 PDF。"));
            }
            let bytes = std::fs::read(path).map_err(|e| format!("无法读取「{name}」：{e}"))?;
            if ext.eq_ignore_ascii_case("xlsx") {
                if template.is_some() {
                    return Err("每册请选择一份 Excel 清单。".to_owned());
                }
                let list = evidence::read_workbook(&bytes).map_err(|e| format!("「{name}」：{e}"))?;
                template = Some(Template { name, bytes, list });
            } else {
                let bytes = Arc::new(bytes);
                let pages = session.page_count_of(&name, &bytes).map_err(|e| format!("「{name}」：{e}"))?;
                if pages == 0 {
                    return Err(format!("「{name}」没有可以组卷的页面。"));
                }
                sources.push(Source { path: path.clone(), name, bytes, pages, suggested: None, chosen: None });
            }
        }
        if let Some(template) = template {
            self.template = Some(template);
            for f in &mut self.files {
                f.chosen = None;
            }
        }
        self.files.extend(sources);
        self.match_names();
        self.merged = matches!(self.files.as_slice(), [f] if f.role().is_none());
        Ok(())
    }
}

fn row_picker(ui: &mut egui::Ui, id: &'static str, rows: &[EvidenceRow], current: PageRole) -> Option<PageRole> {
    let selected = match current {
        PageRole::Row(id) => rows.iter().find(|r| r.row_id == id).map(row_name).unwrap_or_else(|| "待分配".into()),
        _ => "待分配".into(),
    };
    let mut picked = None;
    egui::ComboBox::from_id_salt(id).width(170.0).selected_text(selected).show_ui(ui, |ui| {
        for row in rows {
            let role = PageRole::Row(row.row_id);
            if ui.selectable_label(current == role, row_name(row)).on_hover_text(format!("Excel 第 {} 行", row.row_id)).clicked() {
                picked = Some(role);
            }
        }
        if ui.selectable_label(current == PageRole::Unassigned, "暂留为未归属正文").clicked() {
            picked = Some(PageRole::Unassigned);
        }
    });
    picked
}

impl PdfCraftApp {
    pub fn open_evidence_import(&mut self) {
        if self.single_document_window
            && !self.views.is_empty()
            && let Some(sender) = &self.window_open
        {
            if sender.send(crate::WindowOpen::EvidenceImport).is_err() {
                self.notify("无法打开新的组卷窗口。");
            }
            return;
        }
        self.dialog = Some(Dialog::EvidenceImport);
    }

    fn evidence_files(&mut self, paths: &[PathBuf]) {
        self.evidence_import.error =
            pdfcraft_engine::guard(|| self.evidence_import.import(&self.session, paths)).and_then(|r| r).err().unwrap_or_default();
    }

    pub(crate) fn drop_on_evidence_import(&mut self, files: Vec<egui::DroppedFileHandle>) -> Vec<egui::DroppedFileHandle> {
        if self.dialog != Some(Dialog::EvidenceImport) || files.is_empty() {
            return files;
        }
        self.evidence_files(&files.iter().map(|f| f.path().to_path_buf()).collect::<Vec<_>>());
        Vec::new()
    }

    fn begin_evidence(&mut self) -> Result<(), String> {
        let draft = &self.evidence_import;
        let template = draft.template.as_ref().ok_or("请先导入 Excel 清单。")?;
        let rows = &template.list.rows;
        let merged = draft.merged && draft.files.len() == 1;
        if draft.files.is_empty() || rows.is_empty() {
            return Err("请导入有证据行的清单和至少一份 PDF。".into());
        }
        let (id, phase) = if merged {
            let source = draft.files.first().ok_or("请先导入 PDF。")?;
            let id = self.session.open_new("证据组卷（工作稿）.pdf", source.bytes.clone()).map_err(|e| e.to_string())?;
            let phase = match evidence::suggest_merged(&self.session, id, rows) {
                Ok(Some((reason, roles))) => Phase::Suggested { reason, roles },
                Ok(None) => Phase::Starts(Vec::new()),
                Err(e) => {
                    self.session.close(id);
                    return Err(e.to_string());
                }
            };
            (id, phase)
        } else {
            let files = draft
                .files
                .iter()
                .map(|f| f.role().map(|role| (role, f.name.clone(), f.bytes.clone())).ok_or("请指定待处理文件对应的证据项。"))
                .collect::<Result<Vec<_>, _>>()?;
            let id = evidence::open_grouped(&mut self.session, rows, files).map_err(|e| e.to_string())?;
            (id, Phase::Confirmed)
        };
        self.session.set_reading_colors(id, self.reading_colors);
        let doc = self.session.get(id).ok_or("工作稿打开失败。")?;
        let mut view = DocView::new(id, &doc.info, self.view_defaults);
        let template = self.evidence_import.template.take().ok_or("清单未载入。")?;
        let labels = template.list.rows.iter().map(|row| (row.row_id, row_name(row))).collect();
        let review_open = matches!(phase, Phase::Suggested { .. });
        view.evidence = Some(Bundle {
            template,
            labels,
            phase,
            selected: 0,
            roles: Vec::new(),
            generation: None,
            review_open,
            message: String::new(),
            output: None,
        });
        self.views.push(view);
        self.active = self.views.len().checked_sub(1);
        self.window_closed = false;
        self.select_mode(crate::Mode::AllTools);
        self.select_tool("organize");
        self.evidence_import = ImportDraft::default();
        Ok(())
    }
}

pub(crate) fn import_body(app: &mut PdfCraftApp, ui: &mut egui::Ui) -> bool {
    ui.label(RichText::new("证据组卷").font(theme::semibold(20.0)));
    ui.add_space(6.0);
    ui.label("选择现有证据清单，或将清单和 PDF 一起拖入此处。");
    ui.horizontal_wrapped(|ui| {
        if widgets::ghost_button(ui, "file-spreadsheet", "导入 Excel 清单").clicked() {
            app.ask_one(Ask::File(rfd::AsyncFileDialog::new().add_filter("Excel", &["xlsx"])), None, |app, path| {
                app.evidence_files(&[path]);
            });
        }
        if widgets::ghost_button(ui, "files", "添加 PDF").clicked() {
            app.ask(Ask::Files(rfd::AsyncFileDialog::new().add_filter("PDF", &["pdf"])), None, |app, paths| {
                app.evidence_files(&paths);
            });
        }
    });
    let draft = &mut app.evidence_import;
    let mut go = false;
    let mut close = false;
    if let Some(template) = &draft.template {
        ui.label(RichText::new(format!("{}  ·  {}  ·  {} 项证据", template.name, template.list.sheet_name, template.list.rows.len())).strong());
    }
    if draft.files.len() == 1 {
        ui.horizontal_wrapped(|ui| {
            widgets::radio_value(ui, &mut draft.merged, false, "按文件匹配");
            widgets::radio_value(ui, &mut draft.merged, true, "已合并的大 PDF");
        });
    }
    let mut remove = None;
    let mut shift = None;
    if let Some(template) = &draft.template {
        let rows = &template.list.rows;
        if !draft.merged && !draft.files.is_empty() {
            let matched = draft.files.iter().filter(|f| f.role().is_some()).count();
            ui.label(format!("共 {} 份 PDF，已匹配或指定 {matched} 份，待处理 {} 份", draft.files.len(), draft.files.len().saturating_sub(matched)));
        }
        egui::ScrollArea::vertical().max_height((ui.ctx().content_rect().height() * 0.36).max(100.0)).show(ui, |ui| {
            let len = draft.files.len();
            for (i, file) in draft.files.iter_mut().enumerate() {
                ui.push_id(i, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let heading = if file.suggested.is_none() {
                            file.path
                                .parent()
                                .and_then(Path::file_name)
                                .map(|s| format!("{}/{}", s.to_string_lossy(), file.name))
                                .unwrap_or_else(|| file.name.clone())
                        } else {
                            file.name.clone()
                        };
                        ui.label(format!("{}（{} 页）", heading, file.pages)).on_hover_text(file.path.display().to_string());
                        if !draft.merged {
                            if file.role().is_none() {
                                ui.colored_label(theme::Tokens::get(ui.ctx()).accent_text, "请指定");
                            }
                            if let Some(role) = row_picker(ui, "file-row", rows, file.role().unwrap_or(PageRole::Unassigned)) {
                                file.chosen = Some(role);
                            }
                            if i > 0 && ui.small_button("↑").on_hover_text("调到上一份之前").clicked() {
                                shift = Some((i, i - 1));
                            }
                            if i + 1 < len && ui.small_button("↓").on_hover_text("调到下一份之后").clicked() {
                                shift = Some((i, i + 1));
                            }
                        }
                        if ui.small_button("移除").clicked() {
                            remove = Some(i);
                        }
                    })
                });
            }
        });
        if !draft.merged && !draft.files.is_empty() {
            let linked: std::collections::HashSet<_> = draft
                .files
                .iter()
                .filter_map(|f| match f.role() {
                    Some(PageRole::Row(id)) => Some(id),
                    _ => None,
                })
                .collect();
            let missing: Vec<_> = rows.iter().filter(|r| !linked.contains(&r.row_id)).map(row_name).collect();
            if !missing.is_empty() {
                ui.collapsing(format!("{} 项尚无文件", missing.len()), |ui| {
                    egui::ScrollArea::vertical().id_salt("missing-rows").max_height(90.0).show(ui, |ui| {
                        for name in missing {
                            ui.label(name);
                        }
                    });
                });
            }
        }
    } else if !draft.files.is_empty() {
        ui.label(format!("已载入 {} 份 PDF，导入清单后开始匹配。", draft.files.len()));
    }
    if let Some(i) = remove {
        draft.files.remove(i);
        draft.match_names();
        draft.merged = false;
    } else if let Some((a, b)) = shift {
        draft.files.swap(a, b);
    }
    if !draft.error.is_empty() {
        ui.colored_label(crate::combine_ui::ERROR, &draft.error);
    }
    ui.separator();
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let enabled = draft.template.is_some() && !draft.files.is_empty() && (draft.merged || draft.files.iter().all(|f| f.role().is_some()));
        let label = if draft.merged { "核对合并 PDF" } else { "确认匹配并开始编排" };
        go = ui.add_enabled_ui(enabled, |ui| widgets::pill_button(ui, label, true)).inner.clicked();
        close = widgets::pill_button(ui, "关闭", false).clicked();
    });
    if go {
        match pdfcraft_engine::guard(|| app.begin_evidence()).and_then(|r| r) {
            Ok(()) => return true,
            Err(e) => app.evidence_import.error = e,
        }
    }
    close
}

enum Phase {
    Confirmed,
    Suggested { reason: String, roles: Vec<PageRole> },
    // One slot per visited evidence row. None explicitly skips a row with no body.
    Starts(Vec<Option<usize>>),
}

pub(crate) struct Bundle {
    template: Template,
    labels: HashMap<u32, String>,
    phase: Phase,
    selected: usize,
    roles: Vec<PageRole>,
    generation: Option<u64>,
    review_open: bool,
    message: String,
    output: Option<PathBuf>,
}

impl Bundle {
    pub(crate) fn marking(&self) -> bool {
        matches!(&self.phase, Phase::Starts(_))
    }

    /// A click on an ordinary grid thumbnail also sets this evidence item's start.
    pub(crate) fn pick_start(&mut self, page: usize) {
        let Phase::Starts(starts) = &mut self.phase else { return };
        if starts.len() >= self.template.list.rows.len() {
            return;
        }
        if starts.iter().rev().flatten().next().is_some_and(|previous| page <= *previous) {
            self.message = "本项首页须排在上一项首页之后。可先撤回上一项。".into();
            return;
        }
        self.message.clear();
        starts.push(Some(page));
    }

    fn visible_role(&self, page: usize) -> PageRole {
        match &self.phase {
            Phase::Suggested { roles, .. } => roles.get(page).copied(),
            Phase::Confirmed => self.roles.get(page).copied(),
            Phase::Starts(starts) => starts
                .iter()
                .zip(&self.template.list.rows)
                .rev()
                .find_map(|(start, row)| start.filter(|&first| first <= page).map(|_| PageRole::Row(row.row_id))),
        }
        .unwrap_or(PageRole::Unassigned)
    }

    pub(crate) fn page_label(&self, page: usize) -> String {
        match self.visible_role(page) {
            PageRole::Row(row) => self.labels.get(&row).cloned().unwrap_or_else(|| "归属待核对".into()),
            PageRole::Divider => "分隔页".into(),
            PageRole::Unassigned => "未归属".into(),
        }
    }

    fn proposed(&self, count: usize) -> Result<Vec<PageRole>, String> {
        match &self.phase {
            Phase::Starts(starts) => {
                if starts.len() != self.template.list.rows.len() {
                    return Err("请点完各项首页，或跳过没有正文的证据项。".into());
                }
                let marks: Vec<_> = starts.iter().zip(&self.template.list.rows).filter_map(|(p, r)| p.map(|p| (p, r.row_id))).collect();
                evidence::roles_from_starts(count, &marks).map_err(|e| e.to_string())
            }
            Phase::Suggested { roles, .. } if roles.len() == count => Ok(roles.clone()),
            _ => Err("请重新核对各项首页。".into()),
        }
    }
}

impl PdfCraftApp {
    pub(crate) fn evidence_state(&self) -> serde_json::Value {
        let draft = &self.evidence_import;
        let bundle = self.active.and_then(|i| self.views.get(i)).and_then(|v| v.evidence.as_ref());
        serde_json::json!({
            "importing": self.dialog == Some(Dialog::EvidenceImport),
            "template": draft.template.as_ref().map(|t| &t.name),
            "files": draft.files.iter().map(|f| &f.name).collect::<Vec<_>>(),
            "import_error": draft.error,
            "workbook": bundle.map(|b| &b.template.name),
            "phase": bundle.map(|b| match b.phase { Phase::Suggested {..} => "suggested", Phase::Starts(_) => "starts", Phase::Confirmed => "confirmed" }),
            "marked": bundle.and_then(|b| match &b.phase { Phase::Starts(s) => Some(s), _ => None }),
            "roles": bundle.map(|b| b.roles.iter().map(|r| match r {
                PageRole::Row(id) => serde_json::json!(id),
                PageRole::Divider => serde_json::json!("divider"),
                PageRole::Unassigned => serde_json::Value::Null,
            }).collect::<Vec<_>>()),
            "output": bundle.and_then(|b| b.output.as_ref()),
            "message": bundle.map(|b| &b.message),
        })
    }

    fn export_evidence(&self, id: DocId, parent: &Path) -> Result<PathBuf, String> {
        let bundle = self.views.iter().find(|v| v.id == id).and_then(|v| v.evidence.as_ref()).ok_or("证据工作稿已关闭。")?;
        if !matches!(bundle.phase, Phase::Confirmed) {
            return Err("请先确认页面分组。".into());
        }
        let (pdf, ranges) = evidence::export_pdf(&self.session, id, &bundle.template.list.rows).map_err(|e| e.to_string())?;
        let xlsx = evidence::update_workbook(&bundle.template.bytes, &bundle.template.list, &ranges).map_err(|e| e.to_string())?;
        pdfcraft_platform::evidence_output::write_bundle(parent, &pdf, &xlsx).map_err(|e| e.to_string())
    }

    fn pick_evidence_output(&mut self, id: DocId) {
        let picker = rfd::AsyncFileDialog::new().set_title("选择证据册和清单的导出位置");
        self.ask_one(Ask::Folder(picker), Some(id), move |app, parent| {
            let result = pdfcraft_engine::guard(|| app.export_evidence(id, &parent)).and_then(|r| r);
            if let Some(bundle) = app.views.iter_mut().find(|v| v.id == id).and_then(|v| v.evidence.as_mut()) {
                match result {
                    Ok(path) => {
                        bundle.output = Some(path);
                        bundle.message.clear();
                    }
                    Err(e) => {
                        bundle.message = e;
                    }
                }
            }
        });
    }
}

fn physical_ranges(pages: &[usize]) -> String {
    if pages.is_empty() {
        return "—".into();
    }
    // count=0 disables the 'all pages' shortcut, leaving literal physical positions.
    crate::combine_ui::range_of(pages, 0)
}

enum Action {
    Apply(Vec<(usize, PageRole)>),
    Confirm(Vec<(usize, PageRole)>),
    Export,
    Grid,
}

pub(crate) fn workspace_bar(app: &mut PdfCraftApp, index: usize, ui: &mut egui::Ui) {
    if app.active != Some(index) {
        return;
    }
    let Some(view) = app.views.get_mut(index) else { return };
    if view.evidence.is_none() {
        return;
    }
    let target = view.target_pages();
    let id = view.id;
    let Some(doc) = app.session.get(id) else { return };
    let count = doc.info.pages.len();
    let generation = doc.edit_generation();
    let Some(bundle) = view.evidence.as_mut() else { return };
    if bundle.generation != Some(generation) {
        if bundle.generation.is_some() && !matches!(bundle.phase, Phase::Confirmed) {
            bundle.phase = Phase::Starts(Vec::new());
            bundle.message = "页面已编辑，请按当前顺序重新点选各项首页。".into();
        }
        match evidence::page_roles(&app.session, id) {
            Ok(roles) => {
                bundle.roles = roles;
            }
            Err(e) => {
                bundle.roles.clear();
                bundle.message = e.to_string();
            }
        }
        bundle.generation = Some(generation);
    }
    let mut action = None;
    let tokens = theme::Tokens::get(ui.ctx());
    egui::Frame::NONE.fill(tokens.card).inner_margin(egui::Margin::symmetric(12, 6)).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("证据组卷").font(theme::semibold(16.0)));
            ui.label(RichText::new(format!("{} · {} 项", bundle.template.name, bundle.template.list.rows.len())).color(tokens.text_muted));
            let review_label = if bundle.review_open { "收起清单" } else { "查看分组" };
            if ui.small_button(review_label).clicked() {
                bundle.review_open = !bundle.review_open;
            }
            if !view.organize && ui.button("页面编排").clicked() {
                action = Some(Action::Grid);
            }
        });
        if bundle.review_open {
            let mut pages: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
            for page in 0..count {
                if let PageRole::Row(row) = bundle.visible_role(page) {
                    pages.entry(row).or_default().push(page);
                }
            }
            egui::ScrollArea::vertical().id_salt("evidence-review-rows").max_height(120.0).show(ui, |ui| {
                for row in &bundle.template.list.rows {
                    let locations = pages.get(&row.row_id).map_or("—".into(), |ps| physical_ranges(ps));
                    ui.label(format!("{}　·　PDF 第 {} 页", row_name(row), locations));
                }
            });
        }
        match &mut bundle.phase {
            Phase::Suggested { reason, .. } => {
                ui.label(format!("{reason}。请按缩略图的证据名称核对分组。"));
                ui.horizontal_wrapped(|ui| {
                    if ui.button("确认分组").clicked() {
                        match bundle.proposed(count) {
                            Ok(roles) => action = Some(Action::Confirm(roles.into_iter().enumerate().collect())),
                            Err(e) => bundle.message = e,
                        }
                    }
                    if ui.button("重新点选首页").clicked() {
                        bundle.phase = Phase::Starts(Vec::new());
                        bundle.message.clear();
                    }
                });
            }
            Phase::Starts(starts) => {
                let total = bundle.template.list.rows.len();
                let complete = starts.len() == total;
                if let Some(row) = bundle.template.list.rows.get(starts.len()) {
                    ui.label(RichText::new(format!("请点选「{}」的首页（{}/{}）", row_name(row), starts.len() + 1, total)).strong());
                } else {
                    ui.label("各项首页已标记，可查看分组后确认。");
                }
                let mut confirm = false;
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(!complete, egui::Button::new("本项无正文")).clicked() {
                        starts.push(None);
                    }
                    if ui.add_enabled(!starts.is_empty(), egui::Button::new("撤回上一项")).clicked() {
                        starts.pop();
                        bundle.message.clear();
                    }
                    confirm = ui.add_enabled(complete, egui::Button::new("确认分组")).clicked();
                });
                if confirm {
                    match bundle.proposed(count) {
                        Ok(roles) => action = Some(Action::Confirm(roles.into_iter().enumerate().collect())),
                        Err(e) => bundle.message = e,
                    }
                }
            }
            Phase::Confirmed => {
                let rows = &bundle.template.list.rows;
                let mut picked = bundle.selected;
                ui.horizontal_wrapped(|ui| {
                    egui::ComboBox::from_id_salt("organize-evidence-row")
                        .width(160.0)
                        .selected_text(rows.get(picked).map(row_name).unwrap_or_default())
                        .show_ui(ui, |ui| {
                            for (i, row) in rows.iter().enumerate() {
                                ui.selectable_value(&mut picked, i, row_name(row));
                            }
                        });
                    if let Some(row) = rows.get(picked)
                        && ui.button("所选页归入本项").clicked()
                    {
                        action = Some(Action::Apply(target.iter().map(|&p| (p, PageRole::Row(row.row_id))).collect()));
                    }
                    if ui.button("设为分隔页").on_hover_text("保留所选页，导出时跳过正文编号").clicked() {
                        action = Some(Action::Apply(target.iter().map(|&p| (p, PageRole::Divider)).collect()));
                    }
                    let ready = bundle.roles.len() == count
                        && !bundle.roles.contains(&PageRole::Unassigned)
                        && bundle.roles.iter().any(|r| matches!(r, PageRole::Row(_)));
                    if ui
                        .add_enabled(ready, egui::Button::new("生成证据册并更新清单"))
                        .on_disabled_hover_text("请先指定每一页的证据归属或设为分隔页，并保留至少一页正文。")
                        .clicked()
                    {
                        action = Some(Action::Export);
                    }
                });
                bundle.selected = picked;
                let unassigned: Vec<_> = bundle.roles.iter().enumerate().filter(|(_, role)| **role == PageRole::Unassigned).map(|(p, _)| p).collect();
                if !unassigned.is_empty() {
                    ui.colored_label(tokens.accent_text, format!("待指定归属的正文页：{}", physical_ranges(&unassigned)));
                }
            }
        }
        if !bundle.message.is_empty() {
            ui.colored_label(crate::combine_ui::ERROR, &bundle.message);
        }
        if let Some(output) = &bundle.output {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("最近导出到 {}", output.display()));
                if ui.small_button("显示导出文件").clicked()
                    && let Err(e) = crate::tab_context::reveal(&output.join("证据册.pdf"))
                {
                    bundle.message = e;
                }
            });
        }
    });
    ui.separator();
    let confirm = matches!(&action, Some(Action::Confirm(_)));
    match action {
        Some(Action::Confirm(assignments) | Action::Apply(assignments)) => {
            if app.apply_edit(Edit::SetEvidenceRoles { assignments })
                && let Some(bundle) = app.views.get_mut(index).and_then(|v| v.evidence.as_mut())
            {
                if confirm {
                    bundle.phase = Phase::Confirmed;
                }
                bundle.message.clear();
            }
        }
        Some(Action::Grid) => app.select_tool("organize"),
        Some(Action::Export) => app.pick_evidence_output(id),
        None => {}
    }
}
