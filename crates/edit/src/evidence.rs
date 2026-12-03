//! Visible bundle folios. A private stream tag lets a new export replace just these numbers.

use super::{EditError, contents, helvetica_width, matrix_number, n, page_list, place_tagged, stream_tag};
use pdfcraft_cos::{Dict, Document, Object};

const TAG: &str = "PdfCraftEvidenceNumber";

/// Replace evidence folios for all physical pages. `None` leaves a divider unnumbered.
/// The caller works on a private export copy. Source text, including ordinary footers and
/// other tools' page numbers, stays intact. Handles crop, rotation and UserUnit in display space.
pub fn number_evidence_pages(doc: &mut Document, numbers: &[Option<usize>]) -> Result<(), EditError> {
    let pages = page_list(doc);
    if pages.len() != numbers.len() {
        return Err(EditError::Invalid("PDF 页数与组卷页数不一致".into()));
    }
    let mut font = Dict::new();
    font.set(b"Type".to_vec(), Object::name("Font"));
    font.set(b"Subtype".to_vec(), Object::name("Type1"));
    font.set(b"BaseFont".to_vec(), Object::name("Helvetica"));
    font.set(b"Encoding".to_vec(), Object::name("WinAnsiEncoding"));
    for (page, number) in pages.iter().zip(numbers) {
        let mut list = contents(doc, page)?;
        let before = list.len();
        list.retain(|o| stream_tag(doc, o).as_deref() != Some(TAG));
        if list.len() != before {
            doc.update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Array(list)))?;
        }
        let Some(number) = number else { continue };
        let mut resources = page.dict.get(b"Resources").and_then(|r| doc.resolve(r).as_dict().cloned()).unwrap_or_default();
        let mut fonts = resources.get(b"Font").and_then(|r| doc.resolve(r).as_dict().cloned()).unwrap_or_default();
        // Never replace a source font, even if a producer used our preferred resource name.
        let name = (0..=fonts.len())
            .map(|i| if i == 0 { "PCEvidenceDigits".into() } else { format!("PCEvidenceDigits{i}") })
            .find(|name| fonts.get(name.as_bytes()).is_none_or(|v| doc.resolve(v).as_dict() == Some(&font)))
            .ok_or_else(|| EditError::Invalid("无法分配页码字体".into()))?;
        fonts.set(name.as_bytes().to_vec(), Object::Dict(font.clone()));
        resources.set(b"Font".to_vec(), Object::Dict(fonts));
        doc.update_dict(page.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources)))?;

        let (width, height) = page.display_size(doc);
        if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
            return Err(EditError::Invalid(format!("正文第 {number} 页尺寸无效")));
        }
        let digits = number.to_string();
        let size = 11.0_f64.min(height * 0.2).min(width * 0.8 / helvetica_width(&digits, 1.0));
        let x = (width - helvetica_width(&digits, size)) * 0.5;
        let y = 18.0_f64.min(height * 0.09);
        let matrix = page.view_matrix(doc).map(matrix_number).join(" ");
        // A narrow white box on the scanned material keeps the digits readable over a dark scan.
        let content = format!(
            "q\n/Artifact <</Type /Pagination /Subtype /Footer>> BDC\n{matrix} cm\n1 g\n{} {} {} {} re f\n0 g\nBT\n/{name} {} Tf\n1 0 0 1 {} {} Tm ({digits}) Tj\nET\nEMC\nQ\n",
            n(x - size * 0.16),
            n(y - size * 0.18),
            n(helvetica_width(&digits, size) + size * 0.32),
            n(size * 1.04),
            n(size),
            n(x),
            n(y)
        );
        place_tagged(doc, page, TAG, content.into_bytes(), false)?;
    }
    Ok(())
}
