use super::*;
use crate::{BoxSpec, Edit, PageBox};
use pdfcraft_render::PageRenderer;

fn row(row_id: u32, serial: &str, name: &str, pages: &str) -> EvidenceRow {
    EvidenceRow { row_id, serial: serial.into(), name: name.into(), pages: pages.into() }
}

#[test]
fn matches_only_concordant_names_and_numbers_and_flags_duplicate_files() {
    let rows = [row(7, "1", "合同", ""), row(9, "2", "回执", "")];
    let files = [
        "02.回执.pdf",
        "证据01 合同-附件1.pdf",
        "合同-附件2.pdf",
        "2 合同.pdf",
        "账本.pdf",
        "3合同.pdf",
        "/一组/合同.pdf",
        "/二组/合同.pdf",
        "2.pdf",
    ];
    assert_eq!(match_files(&rows, &files.map(str::to_owned)), [Some(9), Some(7), Some(7), None, None, None, None, None, Some(9)]);
    assert_eq!(match_file(&rows, "证据二 回执.pdf"), Some(9));
    let duplicate = [row(7, "1", "回执", ""), row(9, "2", "回执", "")];
    assert_eq!(match_file(&duplicate, "回执.pdf"), None);
}

#[test]
fn merged_bookmarks_and_list_must_agree_and_never_guess_a_missing_boundary() {
    let mut s = Session::new();
    let bytes = s.create_blank(240.0, 320.0, 4).unwrap();
    let id = s.open_new("已合并.pdf", bytes).unwrap();
    let manual = [row(7, "1", "合同", ""), row(9, "2", "回执", "")];
    assert_eq!(suggest_merged(&s, id, &manual).unwrap(), None);
    let sheet = [row(7, "1", "合同", "1-2"), row(9, "2", "回执", "3-4")];
    let expected = roles_from_starts(4, &[(0, 7), (2, 9)]).unwrap();
    assert_eq!(suggest_merged(&s, id, &sheet).unwrap().unwrap().1, expected);
    let mut sheet_with_empty = sheet.to_vec();
    sheet_with_empty.push(row(11, "3", "流水", ""));
    assert_eq!(suggest_merged(&s, id, &sheet_with_empty).unwrap().unwrap().1, expected);
    assert!(roles_from_starts(4, &[(3, 7), (1, 9)]).is_err());
    assert!(roles_from_starts(4, &[(0, 7), (1, 7)]).is_err());
    assert!(roles_from_starts(4, &[(0, 7), (5, 9)]).is_err());
    assert_eq!(roles_from_starts(4, &[(1, 7), (3, 9)]).unwrap()[0], PageRole::Unassigned);
    for (index, title, page) in [(0, "01 合同", 0), (1, "02 回执", 2)] {
        s.apply(id, Edit::AddBookmark { parent: vec![], index, title: title.into(), page }).unwrap();
    }
    assert_eq!(suggest_merged(&s, id, &manual).unwrap().unwrap().1, expected);
    assert_eq!(suggest_merged(&s, id, &sheet).unwrap().unwrap().0, "书签和清单页码");
    s.apply(id, Edit::SetBookmarkPage { path: vec![1], page: 1 }).unwrap();
    assert_eq!(suggest_merged(&s, id, &sheet).unwrap(), None);
    let gapped = [row(7, "1", "合同", "1"), row(9, "2", "回执", "4")];
    let separate = s.open_new("无书签.pdf", s.create_blank(240.0, 320.0, 4).unwrap()).unwrap();
    assert_eq!(suggest_merged(&s, separate, &gapped).unwrap(), None);
}

#[test]
fn group_edit_then_export_with_gaps_rotation_and_divider_without_double_stamping() {
    let rows = [row(7, "1", "合同", ""), row(9, "2", "回执", ""), row(11, "3", "流水", "")];
    let mut s = Session::new();
    let a = s.create_blank(240.0, 320.0, 2).unwrap();
    let b = s.create_blank(240.0, 320.0, 1).unwrap();
    let id = open_grouped(
        &mut s,
        &rows,
        vec![(9_u32, "回执.pdf".into(), b.clone()), (7, "合同.pdf".into(), a.clone()), (7, "合同附件.pdf".into(), b.clone())],
    )
    .unwrap();
    use PageRole::{Divider, Row, Unassigned};
    assert_eq!(page_roles(&s, id).unwrap(), [Row(7), Row(7), Row(7), Row(9)]);
    s.apply(id, Edit::InsertBlankPage { at: 1, width: 240.0, height: 320.0 }).unwrap();
    assert!(export_pdf(&s, id, &rows).unwrap_err().to_string().contains("物理第 2 页"));
    s.apply(id, Edit::SetEvidenceRoles { assignments: vec![(1, Divider)] }).unwrap();
    s.apply(id, Edit::DeletePages { pages: vec![2] }).unwrap();
    s.apply(id, Edit::ReplacePages { pages: vec![2], name: "替换.pdf".into(), bytes: b, src_pages: vec![0] }).unwrap();
    assert_eq!(page_roles(&s, id).unwrap(), [Row(7), Divider, Row(7), Row(9)]);
    s.apply(id, Edit::MovePages { pages: vec![3], to: 2 }).unwrap();
    s.apply(id, Edit::DuplicatePages { pages: vec![0] }).unwrap();
    assert_eq!(page_roles(&s, id).unwrap(), [Row(7), Row(7), Divider, Row(9), Row(7)]);
    s.undo(id).unwrap();
    assert_eq!(page_roles(&s, id).unwrap(), [Row(7), Divider, Row(9), Row(7)]);
    s.redo(id).unwrap();
    s.undo(id).unwrap();
    s.apply(id, Edit::RotatePages { pages: vec![0], degrees: 90 }).unwrap();
    s.apply(id, Edit::SetPageBox { pages: vec![0], which: PageBox::Crop, spec: BoxSpec::Rect([20.0, 10.0, 220.0, 280.0]) }).unwrap();
    let working = s.get(id).unwrap().bytes.clone();
    let (pdf, ranges) = export_pdf(&s, id, &rows).unwrap();
    assert_eq!(ranges, BTreeMap::from([(7, "1、3".into()), (9, "2".into()), (11, "".into())]));
    let mut reader = PageRenderer::new(pdf.clone(), Default::default());
    assert_eq!(reader.page_count(), 4);
    let displays: Vec<_> = (0..4).map(|p| reader.filtered_text(p, Default::default()).unwrap()).collect();
    assert_eq!(displays.iter().map(|p| p.plain_text()).collect::<Vec<_>>(), ["1", "", "2", "3"]);
    // Bottom centre of the cropped, rotated 270 x 200 point view.
    let [x0, y0, x1, y1] = displays[0].glyphs[0].rect;
    assert!(((x0 + x1) * 0.5 - 135.0).abs() < 2.5 && y0 > 155.0 && y1 < 200.0, "{:?}", displays[0].glyphs[0]);
    let (again, _) = export_pdf(&s, id, &rows).unwrap();
    assert!(Arc::ptr_eq(&s.get(id).unwrap().bytes, &working));
    let mut again = PageRenderer::new(again, Default::default());
    assert_eq!(again.filtered_text(0, Default::default()).unwrap().plain_text(), "1");
    // Even if the user explicitly starts over from the exported PDF, old generated numbers
    // are replaced (or removed when the user turns a formerly numbered page into a divider).
    let again_id = s.open_new("上一版.pdf", pdf).unwrap();
    assert_eq!(page_roles(&s, again_id).unwrap(), [Unassigned; 4]);
    s.apply(again_id, Edit::SetEvidenceRoles { assignments: vec![(0, Divider), (1, Row(7)), (2, Row(7)), (3, Row(9))] }).unwrap();
    let (second, _) = export_pdf(&s, again_id, &rows).unwrap();
    let mut reader = PageRenderer::new(second, Default::default());
    assert_eq!((0..4).map(|p| reader.filtered_text(p, Default::default()).unwrap().plain_text()).collect::<Vec<_>>(), ["", "1", "2", "3"]);
}

#[test]
fn imported_working_pages_cannot_claim_rows_in_another_bundle() {
    use PageRole::{Row, Unassigned};
    let rows = [row(8, "1", "回执", "")];
    let mut s = Session::new();
    let src = s.create_blank(220.0, 300.0, 1).unwrap();
    let first = open_grouped(&mut s, &rows, vec![(8_u32, "回执.pdf".into(), src.clone())]).unwrap();
    let second = open_grouped(&mut s, &rows, vec![(8_u32, "回执.pdf".into(), src)]).unwrap();
    let foreign = s.get(first).unwrap().bytes.clone();
    s.apply(
        second,
        Edit::InsertPagesFrom {
            name: "另一工作稿.pdf".into(), bytes: foreign, pages: None, at: 0, field_conflicts: crate::FieldConflicts::Rename
        },
    )
    .unwrap();
    assert_eq!(page_roles(&s, second).unwrap(), [Unassigned, Row(8)]);
}

#[test]
fn a_predating_footer_and_its_font_stay_in_the_export() {
    let rows = [row(8, "1", "回执", "")];
    let mut s = Session::new();
    let source = s.open_new("source.pdf", s.create_blank(240.0, 320.0, 1).unwrap()).unwrap();
    let mut header = crate::HeaderFooter::default();
    header.text[1] = "Original reference".into();
    s.apply(source, Edit::AddHeaderFooter { pages: vec![0], settings: header, replace: false }).unwrap();
    let mut cos = s.cos(source).unwrap().clone();
    let p = pdfcraft_model::pages(&cos).remove(0);
    let mut res = cos.resolve(p.dict.get(b"Resources").unwrap()).as_dict().unwrap().clone();
    let mut fonts = cos.resolve(res.get(b"Font").unwrap()).as_dict().unwrap().clone();
    let mut other_font = pdfcraft_cos::Dict::new();
    other_font.set(b"Type".to_vec(), Object::name("Font"));
    other_font.set(b"Subtype".to_vec(), Object::name("Type1"));
    other_font.set(b"BaseFont".to_vec(), Object::name("Courier"));
    fonts.set(b"PCEvidenceDigits".to_vec(), Object::Dict(other_font));
    res.set(b"Font".to_vec(), Object::Dict(fonts));
    cos.update_dict(p.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(res))).unwrap();
    let src = s.write_new(&cos).unwrap();
    let id = open_grouped(&mut s, &rows, vec![(8_u32, "回执.pdf".into(), src)]).unwrap();
    let (out, _) = export_pdf(&s, id, &rows).unwrap();
    let mut rendered = PageRenderer::new(out.clone(), Default::default());
    let text = rendered.filtered_text(0, Default::default()).unwrap().plain_text();
    assert!(text.contains("Original reference") && text.ends_with('1'), "{text}");
    let doc = Cos::open(out).unwrap();
    let p = pdfcraft_model::pages(&doc).remove(0);
    let res = doc.resolve(p.dict.get(b"Resources").unwrap());
    let fonts = doc.resolve(res.as_dict().unwrap().get(b"Font").unwrap());
    let fonts = fonts.as_dict().unwrap();
    assert_eq!(doc.resolve(fonts.get(b"PCEvidenceDigits").unwrap()).as_dict().unwrap().name(b"BaseFont"), Some(b"Courier".as_slice()));
    assert!(fonts.contains(b"PCEvidenceDigits1"));
}
