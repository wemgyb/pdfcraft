use std::collections::{HashMap, HashSet};

use super::{EvidenceRow, PageRole, invalid};
use crate::{DocId, EditError, Session, guard};

fn full_width(c: char) -> char {
    if ('！'..='～').contains(&c) { char::from_u32(u32::from(c) - 0xfee0).unwrap_or(c) } else { c }
}

fn normal(s: &str) -> String {
    s.chars().map(full_width).filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

fn stem(s: &str) -> &str {
    let name = s.rsplit(['/', '\\']).next().unwrap_or(s).trim();
    name.rsplit_once('.').filter(|(_, ext)| ext.eq_ignore_ascii_case("pdf")).map_or(name, |(s, _)| s)
}

fn serial_norm(s: &str) -> String {
    let serial = s.trim().trim_start_matches("证据").trim().trim_start_matches('第').trim_end_matches(['号', '项', '、']);
    let serial: String = serial.chars().map(full_width).filter(|c| !c.is_whitespace()).collect();
    // Keep dots in compound identifiers so 1.2 cannot equal 12.
    serial
        .split('.')
        .map(|piece| {
            if !piece.is_empty() && piece.bytes().all(|c| c.is_ascii_digit()) {
                let significant = piece.trim_start_matches('0');
                return if significant.is_empty() { "0".into() } else { significant.into() };
            }
            chinese_serial(piece).map_or_else(|| piece.to_owned(), |n| n.to_string())
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn chinese_serial(s: &str) -> Option<u32> {
    // Only accept conventional canonical small Chinese numerals. This keeps dates/names and
    // malformed serials out of automatic matches. Digit-by-digit forms and larger numbers can
    // still match the worksheet literally.
    if s.is_empty() {
        return None;
    }
    let digit = |c| "零一二三四五六七八九".chars().position(|x| x == c).and_then(|v| u32::try_from(v).ok());
    let mut chars = s.chars();
    let first = chars.next()?;
    let (tens, unit) = if first == '十' {
        (1, chars.next())
    } else {
        let d = digit(first)?;
        match chars.next() {
            None => return Some(d),
            Some('十') if d >= 2 => (d, chars.next()),
            _ => return None,
        }
    };
    if chars.next().is_some() {
        return None;
    }
    let unit = match unit {
        Some(ch) => digit(ch).filter(|d| *d > 0)?,
        None => 0,
    };
    Some(tens * 10 + unit)
}

fn is_han_numeral(c: char) -> bool {
    "〇零一二三四五六七八九十百千万".contains(c)
}

fn serial_prefix(s: &str) -> Option<(&str, &str)> {
    let text = s.trim().trim_start_matches("证据").trim().trim_start_matches(['第', '[', '(']).trim_start();
    let mut end = 0usize;
    let mut it = text.char_indices().peekable();
    while let Some((at, c)) = it.next() {
        if c.is_ascii_digit() || is_han_numeral(c) || (c == '.' && it.peek().is_some_and(|(_, n)| n.is_ascii_digit())) {
            end = at.saturating_add(c.len_utf8());
        } else {
            break;
        }
    }
    let number = text.get(..end).filter(|s| !s.is_empty())?;
    let rest = text.get(end..)?.trim_start_matches(|c: char| !c.is_alphanumeric()).trim_start_matches(['号', '项']);
    Some((number, rest))
}

fn is_part(s: &str) -> bool {
    if ["上册", "下册", "中册", "上", "下"].contains(&s) {
        return true;
    }
    ["附件", "分册", "part", "第"].iter().any(|prefix| {
        s.strip_prefix(prefix).is_some_and(|suffix| {
            let suffix = suffix.trim_end_matches("部分").trim_end_matches(['册', '卷', '份']);
            !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit() || is_han_numeral(c))
        })
    })
}

// The lookup keeps duplicate keys ambiguous. Building it once avoids repeatedly normalizing the
// whole worksheet for each file (and for every bookmark in a large existing bundle).
#[derive(Default)]
struct Index {
    names: HashMap<String, Hit>,
    serials: HashMap<String, Hit>,
}

fn index_value(map: &mut HashMap<String, Hit>, key: String, id: u32) {
    if !key.is_empty() {
        map.entry(key).and_modify(|r| *r = Hit::Ambiguous).or_insert(Hit::Row(id));
    }
}

impl Index {
    fn new(rows: &[EvidenceRow]) -> Self {
        let mut index = Self::default();
        for row in rows {
            index_value(&mut index.names, normal(&row.name), row.row_id);
            index_value(&mut index.serials, serial_norm(&row.serial), row.row_id);
        }
        index
    }

    fn by_name(&self, actual: &str) -> Hit {
        let mut found = self.names.get(actual).copied().unwrap_or_default();
        let suffixes = ["上册", "下册", "中册", "上", "下", "附件", "分册", "part", "第"];
        for suffix in suffixes {
            if let Some((base, _)) = actual.rsplit_once(suffix)
                && !base.is_empty()
                && is_part(actual.get(base.len()..).unwrap_or_default())
                && let Some(&id) = self.names.get(base)
            {
                found = found.merge(id);
            }
        }
        found
    }

    fn match_name(&self, filename: &str) -> Option<u32> {
        let name: String = stem(filename).chars().map(full_width).collect();
        let whole = self.by_name(&normal(&name));
        let Some((number, rest)) = serial_prefix(&name) else { return whole.row() };
        let serial = self.serials.get(&serial_norm(number)).copied().unwrap_or_default();
        let rest = normal(rest);
        let candidate = whole.merge(self.by_name(&rest));
        match (candidate, serial) {
            (Hit::Row(a), Hit::Row(b)) if a == b => Some(a),
            // A date or number may belong to the actual name. Never disregard an unknown
            // leading evidence number to match only the remaining text.
            (Hit::Row(a), Hit::Missing) if whole == Hit::Row(a) => Some(a),
            (Hit::Missing, Hit::Row(b)) if rest.is_empty() => Some(b),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Hit {
    #[default]
    Missing,
    Row(u32),
    Ambiguous,
}
impl Hit {
    fn row(self) -> Option<u32> {
        match self {
            Self::Row(id) => Some(id),
            _ => None,
        }
    }

    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Missing, x) | (x, Self::Missing) => x,
            (a, b) if a == b => a,
            _ => Self::Ambiguous,
        }
    }
}

/// A conflict between a serial and a name, a partial name, and a duplicate name all require a
/// person to decide. Explicit part suffixes (e.g. 合同-附件2) can share the same evidence row.
pub fn match_file(rows: &[EvidenceRow], filename: &str) -> Option<u32> {
    Index::new(rows).match_name(filename)
}

pub fn match_files(rows: &[EvidenceRow], filenames: &[String]) -> Vec<Option<u32>> {
    let index = Index::new(rows);
    let names: Vec<_> = filenames.iter().map(|s| normal(stem(s))).collect();
    let mut seen = HashSet::new();
    let duplicates: HashSet<_> = names.iter().filter(|s| !seen.insert(s.as_str())).map(String::as_str).collect();
    names.iter().zip(filenames).map(|(n, f)| if duplicates.contains(n.as_str()) { None } else { index.match_name(f) }).collect()
}

/// Starts are physical, zero-based indices in workbook order. Pages before the first selected
/// start have an explicit unassigned role; the user can then designate front matter as dividers.
pub fn roles_from_starts(count: usize, starts: &[(usize, u32)]) -> Result<Vec<PageRole>, EditError> {
    if count == 0 || count > 1_000_000 || starts.is_empty() {
        return Err(invalid("请先指定证据的首页"));
    }
    if starts.windows(2).any(|w| matches!(w,[a,b] if a.0 >= b.0)) {
        return Err(invalid("各项的首页必须按清单次序递增，且不能重复"));
    }
    let mut roles = vec![PageRole::Unassigned; count];
    let mut seen = HashSet::new();
    for (index, &(page, row)) in starts.iter().enumerate() {
        if row == 0 || !seen.insert(row) || page >= count {
            return Err(invalid("首页超出文档范围，或对应证据行重复"));
        }
        let end = starts.get(index.saturating_add(1)).map_or(count, |next| next.0);
        let run = roles.get_mut(page..end).ok_or_else(|| invalid("首页超出文档范围"))?;
        run.fill(PageRole::Row(row));
    }
    Ok(roles)
}

fn old_ranges(rows: &[EvidenceRow], count: usize) -> Option<Vec<PageRole>> {
    let mut result = vec![PageRole::Unassigned; count];
    for row in rows {
        let normalized = row.pages.trim().replace([' ', '第', '页'], "").replace(['–', '—', '~', '～', '至', '－'], "-");
        if normalized.is_empty() {
            continue; // An evidence row may have no pages; all actual pages must still be accounted for.
        }
        for run in normalized.split([',', '，', '、', ';', '；', '\n']) {
            let (from, to) = run.split_once('-').unwrap_or((run, run));
            let start = from.parse::<usize>().ok()?.checked_sub(1)?;
            let end = to.parse::<usize>().ok()?;
            if end <= start {
                return None;
            }
            for role in result.get_mut(start..end)? {
                if *role != PageRole::Unassigned {
                    return None;
                }
                *role = PageRole::Row(row.row_id);
            }
        }
    }
    (!result.contains(&PageRole::Unassigned)).then_some(result)
}

/// Only complete and mutually consistent evidence is offered as a batch proposal. Unlocated or
/// ambiguous boundaries (e.g. different counts due to unlocated dividers) require manual starts.
pub fn suggest_merged(session: &Session, id: DocId, rows: &[EvidenceRow]) -> Result<Option<(String, Vec<PageRole>)>, EditError> {
    guard(|| {
        let doc = session.cos(id)?;
        let count = pdfcraft_organize::page_count(doc)?;
        if count == 0 || count > 1_000_000 || rows.is_empty() {
            return Ok(None);
        }
        let index = Index::new(rows);
        let mut positions = HashMap::new();
        let mut ambiguous = false;
        for bookmark in pdfcraft_organize::bookmarks(doc) {
            if let Some(row) = index.match_name(&bookmark.title) {
                if let Some(page) = bookmark.page.filter(|p| *p < count) {
                    if positions.insert(row, page).is_some_and(|old| old != page) {
                        ambiguous = true;
                    }
                } else {
                    ambiguous = true;
                }
            }
        }
        let starts: Option<Vec<_>> = rows.iter().map(|r| positions.get(&r.row_id).map(|&p| (p, r.row_id))).collect();
        let bookmarks = starts.filter(|_| !ambiguous).and_then(|s| roles_from_starts(count, &s).ok());
        let ranges = old_ranges(rows, count);
        // Also compare any usable partial bookmark hints with the sheet. A contradictory
        // partial outline must not silently endorse a complete but stale list of page ranges.
        let disagree = ranges.as_ref().is_some_and(|r| positions.iter().any(|(id, &p)| r.get(p) != Some(&PageRole::Row(*id))));
        Ok(if disagree || ambiguous {
            None
        } else {
            match (bookmarks, ranges) {
                (Some(a), Some(b)) if a == b => Some(("书签和清单页码".into(), a)),
                (Some(_), Some(_)) => None,
                (Some(a), None) => Some(("PDF 书签".into(), a)),
                (None, Some(b)) => Some(("清单页码".into(), b)),
                _ => None,
            }
        })
    })
    .map_err(EditError::Write)?
}
