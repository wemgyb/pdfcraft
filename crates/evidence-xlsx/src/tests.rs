use super::*;
use zip::write::SimpleFileOptions;

const ROOT_RELS: &str =
    r#"<Relationships xmlns="urn:rels"><Relationship Id="book" Type="org/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
const BOOK: &str =
    r#"<workbook xmlns="urn:x" xmlns:r="urn:r"><sheets><sheet name="Notes" r:id="a"/><sheet name="证据清单" r:id="b"/></sheets></workbook>"#;
const BOOK_RELS: &str = r#"<Relationships xmlns="urn:rels"><Relationship Id="a" Type="org/worksheet" Target="/xl/worksheets/notes.xml"/><Relationship Id="b" Type="org/worksheet" Target="worksheets/list.xml"/><Relationship Id="s" Type="org/sharedStrings" Target="texts.xml"/></Relationships>"#;
const STRINGS: &str = r#"<sst xmlns="urn:x"><si><t>序号</t></si><si><r><t>证据</t></r><r><t>名称</t></r><rPh><t>phonetic guide</t></rPh></si><si><t>页码</t></si></sst>"#;
const NOTES: &str =
    r#"<worksheet xmlns="urn:x"><sheetData><row r="1"><c r="B1" t="inlineStr"><is><t>Other tab</t></is></c></row></sheetData></worksheet>"#;
const SHEET: &str = r#"<x:worksheet xmlns:x="urn:x" xmlns:extra="urn:extra"><x:sheetData>
<x:row r="3"><x:c r="A3" t="s"><x:v>0</x:v></x:c><x:c r="B3" t="s"><x:v>1</x:v></x:c><x:c r="D3" t="s"><x:v>2</x:v></x:c></x:row>
<x:row r="4" ht="45"><x:c r="A4"><x:v>1</x:v></x:c><x:c r="B4" t="inlineStr"><x:is><x:t>合同 A</x:t></x:is></x:c><x:c r="C4" t="inlineStr"><x:is><x:t>合成证明内容</x:t></x:is></x:c><x:c r="D4" s="11" extra:flag="&gt;"/></x:row>
<x:row r="5"><x:c r="A5"><x:v>2</x:v></x:c><x:c r="B5" t="inlineStr"><x:is><x:t>材料 B</x:t></x:is></x:c><x:c r="E5"><x:f>1+2</x:f><x:v>3</x:v></x:c></x:row>
</x:sheetData><x:mergeCells><x:mergeCell ref="C4:C5"/></x:mergeCells><x:pageMargins left="0.45" right="0.45"/></x:worksheet>"#;

fn workbook(sheet: &str, notes: &str, book: &str) -> Vec<u8> {
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in [
        ("_rels/.rels", ROOT_RELS),
        ("xl/workbook.xml", book),
        ("xl/_rels/workbook.xml.rels", BOOK_RELS),
        ("xl/styles.xml", "<styles/>"),
        ("xl/drawings/logo.bin", "unchanged bytes"),
        ("xl/texts.xml", STRINGS),
        ("xl/worksheets/list.xml", sheet),
        ("xl/worksheets/notes.xml", notes),
    ] {
        w.start_file(name, SimpleFileOptions::default()).unwrap();
        w.write_all(data.as_bytes()).unwrap();
    }
    w.finish().unwrap().into_inner()
}

#[test]
fn round_trip_patches_only_two_page_cells() {
    let original = workbook(SHEET, NOTES, BOOK);
    let before = read_workbook(&original).unwrap();
    assert_eq!(before.sheet_name, "证据清单");
    assert_eq!(
        before.rows.iter().map(|r| (r.row_id, r.serial.as_str(), r.name.as_str(), r.pages.as_str())).collect::<Vec<_>>(),
        [(4, "1", "合同 A", ""), (5, "2", "材料 B", "")]
    );
    let result = update_workbook(&original, &before, &BTreeMap::from([(4, "1-2、4".into()), (5, "3".into())])).unwrap();
    let after = read_workbook(&result).unwrap();
    assert_eq!(after.rows.iter().map(|r| r.pages.as_str()).collect::<Vec<_>>(), ["1-2、4", "3"]);
    let mut old = open(&original).unwrap();
    let mut new = open(&result).unwrap();
    assert_eq!(old.len(), new.len());
    for name in [
        "_rels/.rels",
        "xl/workbook.xml",
        "xl/_rels/workbook.xml.rels",
        "xl/styles.xml",
        "xl/drawings/logo.bin",
        "xl/texts.xml",
        "xl/worksheets/notes.xml",
    ] {
        let mut budget = MAX_XML_TOTAL;
        assert_eq!(xml_part(&mut old, name, &mut budget).unwrap(), xml_part(&mut new, name, &mut budget).unwrap());
    }
    let mut budget = MAX_PART;
    let output = xml_part(&mut new, "xl/worksheets/list.xml", &mut budget).unwrap();
    let doc = parse(&output).unwrap();
    let old_doc = parse(SHEET).unwrap();
    let changed = |node: &Node<'_, '_>| matches!(node.attribute("r"), Some("D4" | "D5"));
    let mut untouched = output.clone();
    for c in doc.descendants().filter(changed).collect::<Vec<_>>().into_iter().rev() {
        let r = c.range();
        let id = c.attribute("r");
        let old = old_doc.descendants().find(|n| n.attribute("r") == id).map(|n| &SHEET[n.range()]).unwrap_or("");
        untouched.replace_range(r, old);
    }
    assert_eq!(untouched, SHEET);
    let d4 = doc.descendants().find(|n| n.attribute("r") == Some("D4")).unwrap();
    assert_eq!(d4.attribute("s"), Some("11"));
    assert_eq!(d4.attribute(("urn:extra", "flag")), Some(">"));
    assert!(output.find("r=\"D5\"").unwrap() < output.find("r=\"E5\"").unwrap());
    let cleared = update_workbook(&result, &after, &BTreeMap::from([(4, String::new())])).unwrap();
    let reload = read_workbook(&cleared).unwrap();
    assert_eq!(reload.rows[0].pages, "");
    assert_eq!(reload.rows[1].pages, "3");
}

#[test]
fn respects_active_tab_and_rejects_cross_row_page_merges() {
    let both = workbook(SHEET, SHEET, BOOK);
    assert_eq!(read_workbook(&both).unwrap().sheet_name, "Notes");
    let active = BOOK.replace("<sheets>", "<bookViews><workbookView activeTab=\"1\"/></bookViews><sheets>");
    assert_eq!(read_workbook(&workbook(SHEET, SHEET, &active)).unwrap().sheet_name, "证据清单");
    let merged = SHEET.replace("C4:C5", "D4:D5");
    assert!(read_workbook(&workbook(&merged, NOTES, BOOK)).unwrap_err().to_string().contains("D4:D5"));
}

#[test]
fn rejects_stale_or_unknown_rows_and_unreadable_packages() {
    let bytes = workbook(SHEET, NOTES, BOOK);
    let list = read_workbook(&bytes).unwrap();
    assert!(update_workbook(&bytes, &list, &BTreeMap::from([(7, "9".into())])).is_err());
    let other = workbook(&SHEET.replace("合同 A", "别的材料"), NOTES, BOOK);
    assert!(update_workbook(&other, &list, &BTreeMap::from([(4, "2".into())])).is_err());
    assert!(read_workbook(b"not a workbook").is_err());
}
