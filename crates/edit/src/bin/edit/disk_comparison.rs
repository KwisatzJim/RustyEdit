use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use edit::buffer::{TextBuffer, detect_bom};
use edit::framebuffer::IndexedColor;
use edit::helpers::Size;
use edit::tui::{Context, Overflow};
use edit::unicode::strip_newline;

use crate::apperr;
use crate::localization::{LocId, loc};

const MAX_BYTES: usize = 1024 * 1024;
const MAX_CELLS: usize = 1_000_000;
const MAX_ROWS: usize = 400;

#[derive(Debug, PartialEq, Eq)]
enum Row {
    Disk(usize, String),
    Editor(usize, String),
    Same(usize),
}

pub struct DiskComparison {
    rows: Vec<Row>,
    coarse: bool,
    truncated: bool,
}

impl DiskComparison {
    pub fn new(
        path: &Path,
        editor: &TextBuffer,
        disk_encoding: &'static str,
    ) -> apperr::Result<Self> {
        if editor.text_length() > MAX_BYTES {
            return Err(apperr::Error::ComparisonTooLarge);
        }
        let mut disk = Vec::new();
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => {
                if metadata.len() > MAX_BYTES as u64 {
                    return Err(apperr::Error::ComparisonTooLarge);
                }
                File::open(path)?.take((MAX_BYTES + 1) as u64).read_to_end(&mut disk)?;
                if disk.len() > MAX_BYTES {
                    return Err(apperr::Error::ComparisonTooLarge);
                }
            }
            Ok(_) => return Err(io::Error::other("The disk path is not a regular file").into()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let mut decoded = TextBuffer::new(false)?;
        let fallback = if disk_encoding == "UTF-8 BOM" { "UTF-8" } else { disk_encoding };
        let encoding = detect_bom(&disk).unwrap_or(fallback);
        decoded.read_from(&mut disk.as_slice(), Some(encoding), disk.len())?;
        Ok(Self::diff(&contents(&decoded), &contents(editor)))
    }

    fn diff(disk: &[u8], editor: &[u8]) -> Self {
        let disk: Vec<_> = disk.split_inclusive(|&byte| byte == b'\n').collect();
        let editor: Vec<_> = editor.split_inclusive(|&byte| byte == b'\n').collect();
        let prefix = disk.iter().zip(&editor).take_while(|(a, b)| a == b).count();
        let suffix = disk[prefix..]
            .iter()
            .rev()
            .zip(editor[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let removed = &disk[prefix..disk.len() - suffix];
        let added = &editor[prefix..editor.len() - suffix];

        let mut result = Self { rows: Vec::new(), coarse: false, truncated: false };
        if removed.is_empty() && added.is_empty() {
            return result;
        }

        let width = added.len() + 1;
        let cells = (removed.len() + 1).saturating_mul(width);
        result.coarse = !removed.is_empty() && !added.is_empty() && cells > MAX_CELLS;
        let mut budget;
        if result.coarse || removed.is_empty() || added.is_empty() {
            budget = RowBudget::new(removed.len(), added.len());
            result.truncated = budget.disk < removed.len() || budget.editor < added.len();
            result.push_same(&mut budget, prefix);
            for (index, line) in removed.iter().take(budget.disk).enumerate() {
                result.push_change(&mut budget.disk, false, prefix + index + 1, line);
            }
            for (index, line) in added.iter().take(budget.editor).enumerate() {
                result.push_change(&mut budget.editor, true, prefix + index + 1, line);
            }
        } else {
            // Intern lines so finding the longest common subsequence compares integers.
            let mut ids = HashMap::new();
            let line_ids: Vec<_> = removed
                .iter()
                .chain(added)
                .map(|&line| {
                    let next = ids.len();
                    *ids.entry(line).or_insert(next)
                })
                .collect();
            let (disk_ids, editor_ids) = line_ids.split_at(removed.len());
            let mut lcs = vec![0_u32; cells];
            for (i, disk_id) in disk_ids.iter().enumerate().rev() {
                for (j, editor_id) in editor_ids.iter().enumerate().rev() {
                    lcs[i * width + j] = if disk_id == editor_id {
                        1 + lcs[(i + 1) * width + j + 1]
                    } else {
                        lcs[(i + 1) * width + j].max(lcs[i * width + j + 1])
                    };
                }
            }
            let common = lcs[0] as usize;
            budget = RowBudget::new(removed.len() - common, added.len() - common);
            result.push_same(&mut budget, prefix);
            let (mut i, mut j) = (0, 0);
            while i < removed.len() || j < added.len() {
                if i < removed.len() && j < added.len() && disk_ids[i] == editor_ids[j] {
                    result.push_same(&mut budget, 1);
                    i += 1;
                    j += 1;
                } else if i < removed.len()
                    && (j == added.len() || lcs[(i + 1) * width + j] >= lcs[i * width + j + 1])
                {
                    result.push_change(&mut budget.disk, false, prefix + i + 1, removed[i]);
                    i += 1;
                } else {
                    result.push_change(&mut budget.editor, true, prefix + j + 1, added[j]);
                    j += 1;
                }
            }
        }
        result.push_same(&mut budget, suffix);
        result
    }

    fn push_same(&mut self, budget: &mut RowBudget, count: usize) {
        if count == 0 {
            return;
        }
        if let Some(Row::Same(previous)) = self.rows.last_mut() {
            *previous += count;
        } else if budget.context > 0 {
            budget.context -= 1;
            self.rows.push(Row::Same(count));
        }
    }

    fn push_change(&mut self, budget: &mut usize, added: bool, line_number: usize, line: &[u8]) {
        if *budget == 0 {
            self.truncated = true;
            return;
        }
        *budget -= 1;
        let ending = if line.ends_with(b"\r\n") {
            " [CRLF]"
        } else if line.ends_with(b"\n") {
            ""
        } else {
            " [no LF]"
        };
        let text = strip_newline(line);
        let mut preview = String::from_utf8_lossy(&text[..text.len().min(240)])
            .replace(|ch: char| ch.is_control() && ch != '\t', "�")
            .replace('\t', "⇥ ");
        if text.len() > 240 {
            preview.push('…');
        }
        preview.push_str(ending);
        self.rows.push(if added {
            Row::Editor(line_number, preview)
        } else {
            Row::Disk(line_number, preview)
        });
    }

    pub fn draw(&self, ctx: &mut Context) -> bool {
        ctx.modal_begin("disk-comparison", loc(LocId::CompareWithDisk));
        if self.rows.is_empty() {
            ctx.label("same", loc(LocId::CompareSameText));
        } else {
            ctx.label("legend", loc(LocId::CompareLegend));
            let width = (ctx.size().width - 8).clamp(1, 120);
            let height = (ctx.size().height - 8).max(1).min(self.rows.len() as _);
            ctx.scrollarea_begin("changes", Size { width, height });
            ctx.attr_background_rgba(ctx.indexed(IndexedColor::Background));
            ctx.attr_foreground_rgba(ctx.indexed(IndexedColor::Foreground));
            ctx.inherit_focus();
            ctx.list_begin("changes");
            ctx.inherit_focus();
            for row in &self.rows {
                let label = match row {
                    Row::Disk(line, text) => format!("- {line:>5}  {text}"),
                    Row::Editor(line, text) => format!("+ {line:>5}  {text}"),
                    Row::Same(count) => format!(
                        "  …  {}",
                        loc(LocId::CompareUnchanged).replace("{count}", &count.to_string())
                    ),
                };
                ctx.list_item(false, &label);
                ctx.attr_overflow(Overflow::TruncateTail);
            }
            ctx.list_end();
            ctx.scrollarea_end();
        }
        if self.coarse {
            ctx.label("coarse", loc(LocId::CompareCoarse));
        }
        if self.truncated {
            ctx.label("truncated", loc(LocId::CompareTruncated));
        }
        ctx.modal_end()
    }
}

struct RowBudget {
    disk: usize,
    editor: usize,
    context: usize,
}

impl RowBudget {
    fn new(disk_lines: usize, editor_lines: usize) -> Self {
        // Reserve half for each side, then give any unused space to the other.
        let disk = disk_lines.min(MAX_ROWS - editor_lines.min(MAX_ROWS / 2));
        let editor = editor_lines.min(MAX_ROWS - disk);
        Self { disk, editor, context: MAX_ROWS - disk - editor }
    }
}

fn contents(buffer: &TextBuffer) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(buffer.text_length());
    loop {
        let chunk = buffer.read_forward(bytes.len());
        if chunk.is_empty() {
            return bytes;
        }
        bytes.extend_from_slice(chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_separate_changes_and_line_endings() {
        let comparison =
            DiskComparison::diff(b"header\nold\nkeep\nending\r\n", b"header\nnew\nkeep\nending");
        assert_eq!(
            comparison.rows,
            [
                Row::Same(1),
                Row::Disk(2, "old".into()),
                Row::Editor(2, "new".into()),
                Row::Same(1),
                Row::Disk(4, "ending [CRLF]".into()),
                Row::Editor(4, "ending [no LF]".into()),
            ],
        );
        assert!(!comparison.coarse);
        assert!(!comparison.truncated);
    }

    #[test]
    fn compares_using_the_disk_encoding_even_after_a_pending_conversion() {
        use crate::documents::DocumentManager;
        use crate::file_save::tests::TestDir;

        let dir = TestDir::new();
        let path = dir.0.join("legacy.txt");
        fs::write(&path, b"caf\xe9\nold\n").unwrap();

        let mut manager = DocumentManager::default();
        let doc = manager.restore_file(&path).unwrap();
        doc.reread(Some("windows-1252")).unwrap();
        doc.buffer.borrow_mut().set_encoding("UTF-8");
        assert_eq!(doc.disk_encoding, "windows-1252");

        for changed in [b"caf\xe9\nnew\n".as_slice(), b"\xef\xbb\xbfcaf\xc3\xa9\nnew\n".as_slice()]
        {
            fs::write(&path, changed).unwrap();
            let comparison =
                DiskComparison::new(&path, &doc.buffer.borrow(), doc.disk_encoding).unwrap();
            assert_eq!(
                comparison.rows,
                [Row::Same(1), Row::Disk(2, "new".into()), Row::Editor(2, "old".into())],
            );
        }

        doc.reread(Some("windows-1252")).unwrap();
        doc.buffer.borrow_mut().set_encoding("UTF-8");
        doc.save().unwrap();
        assert_eq!(doc.disk_encoding, "UTF-8");
    }

    #[test]
    fn bounds_large_changes_and_reports_omitted_rows() {
        for (disk_lines, editor_lines, coarse, expected_disk) in [
            (1000, 1000, true, 200),
            (450, 450, false, 200),
            (450, 10, false, 390),
            (10, 450, false, 10),
            (450, 0, false, 400),
        ] {
            let comparison =
                DiskComparison::diff(&b"old\n".repeat(disk_lines), &b"new\n".repeat(editor_lines));
            assert_eq!(comparison.rows.len(), MAX_ROWS);
            assert_eq!(comparison.coarse, coarse);
            assert!(comparison.truncated);
            let disk_rows =
                comparison.rows.iter().filter(|row| matches!(row, Row::Disk(..))).count();
            assert_eq!(disk_rows, expected_disk);
            assert_eq!(
                comparison.rows.iter().filter(|row| matches!(row, Row::Editor(..))).count(),
                MAX_ROWS - expected_disk,
            );
        }
    }
}
