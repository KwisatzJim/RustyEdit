// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use edit::buffer::{RcTextBuffer, TextBuffer};
use edit::helpers::{CoordType, Point};
use edit::lsh::{FILE_ASSOCIATIONS, Language, process_file_associations};

use crate::apperr;
use crate::file_save::{FileVersion, SaveTarget, resolve_target};
use crate::recent_files::RecentFiles;
use crate::settings::Settings;
use crate::state::DisplayablePathBuf;

pub struct Document {
    pub buffer: RcTextBuffer,
    pub path: Option<PathBuf>,
    pub dir: Option<DisplayablePathBuf>,
    pub filename: String,
    file_version: Option<FileVersion>,
    pub disk_encoding: &'static str,
    pub new_file_counter: usize,
    pub language_override: Option<Option<&'static Language>>,
}

impl Document {
    pub fn saved_path(&self) -> Option<&Path> {
        self.file_version.as_ref()?;
        self.path.as_deref()
    }

    pub fn save(&mut self) -> apperr::Result<()> {
        let path = self.path.as_deref().expect("Save requires a document path");
        let target = SaveTarget::inspect(path)?;
        if target.version != self.file_version {
            return Err(apperr::Error::FileChanged);
        }
        self.save_to(target)
    }

    fn save_to(&mut self, target: SaveTarget) -> apperr::Result<()> {
        let mut tb = self.buffer.borrow_mut();
        let version = target.write(|file| Ok(tb.write_file_contents(file)?))?;
        tb.mark_as_clean();
        self.disk_encoding = tb.encoding();
        drop(tb);

        self.file_version = Some(version);
        if self.path.as_ref() != Some(&target.path) {
            self.set_path(target.path);
        }
        Ok(())
    }

    pub fn reread(&mut self, encoding: Option<&'static str>) -> apperr::Result<()> {
        let path = self.path.as_deref().expect("Reopen requires a document path");
        let mut file = File::open(path)?;
        let version = FileVersion::from_open_file(&file, path)?;
        let mut buffer = self.buffer.borrow_mut();
        buffer.read_file(&mut file, encoding)?;
        self.disk_encoding = buffer.encoding();
        self.file_version = Some(version);
        Ok(())
    }

    fn set_path(&mut self, path: PathBuf) {
        let filename = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let dir = path.parent().map(ToOwned::to_owned).unwrap_or_default();

        self.filename = filename;
        self.dir = Some(DisplayablePathBuf::from_path(dir));
        self.path = Some(path);

        self.buffer.borrow_mut().set_ruler(if self.filename == "COMMIT_EDITMSG" { 72 } else { 0 });
        self.update_language();
    }

    pub fn auto_detect_language(&mut self) {
        self.language_override = None;
        self.update_language();
    }

    pub fn override_language(&mut self, lang: Option<&'static Language>) {
        self.language_override = Some(lang);
        self.update_language();
    }

    fn update_language(&mut self) {
        self.buffer.borrow_mut().set_language(self.get_language());
    }

    fn get_language(&self) -> Option<&'static Language> {
        if let Some(lang) = self.language_override {
            return lang;
        }

        if let Some(path) = &self.path {
            let settings = Settings::borrow();
            if let Some(lang) = process_file_associations(&settings.file_associations, path) {
                return Some(lang);
            }
            if let Some(lang) = process_file_associations(FILE_ASSOCIATIONS, path) {
                return Some(lang);
            }
        }

        None
    }

    /// Moves the cursor to a 1-based line/char position.
    /// A negative line counts backwards from the end
    /// of the document, e.g. -1 is the last line.
    pub fn cursor_move_to_goto(&self, goto: Point) {
        let mut tb = self.buffer.borrow_mut();
        let x = goto.x.saturating_sub(1);
        let y = if goto.y < 0 {
            tb.logical_line_count().saturating_add(goto.y)
        } else {
            goto.y.saturating_sub(1)
        };
        tb.cursor_move_to_logical(Point { x, y });
    }
}

#[derive(Default)]
pub struct DocumentManager {
    list: Vec<Document>,
    pub recent_files: RecentFiles,
}

impl DocumentManager {
    #[inline]
    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Document> {
        self.list.iter()
    }

    #[inline]
    pub fn active(&self) -> Option<&Document> {
        self.list.last()
    }

    #[inline]
    pub fn active_mut(&mut self) -> Option<&mut Document> {
        self.list.last_mut()
    }

    pub fn update_active<F: FnMut(&Document) -> bool>(&mut self, mut func: F) -> bool {
        let Some(idx) = self.list.iter().rposition(&mut func) else {
            return false;
        };

        // Already active (= last) document matched? Nothing to do.
        if idx == self.list.len() - 1 {
            return false;
        }

        // Otherwise, move the matched document to the end of the list so it becomes active.
        // Uses unsafe, because `rotate_left()` is horrendously bad with -Copt-level=s
        // (it's really almost comical) and I just don't tolerate that.
        // If I'm dead and you're looking to rewrite this use `list.push(list.remove(idx))`.
        unsafe {
            let beg = self.list.as_mut_ptr();
            let doc = beg.add(idx);
            let last = beg.add(self.list.len() - 1);
            let amount = self.list.len() - idx - 1;
            let mut temp = std::mem::MaybeUninit::<Document>::uninit();

            // Make a backup of the document
            std::ptr::copy_nonoverlapping(doc, temp.as_mut_ptr(), 1);
            // Shift the rest to the front
            std::ptr::copy(doc.add(1), doc, amount);
            // Move the backup to the end
            std::ptr::copy_nonoverlapping(temp.as_ptr(), last, 1);
        }

        true
    }

    pub fn remove_active(&mut self) {
        self.list.pop();
    }

    pub fn add_untitled(&mut self) -> apperr::Result<&mut Document> {
        let buffer = Self::create_buffer()?;
        let mut doc = Document {
            buffer,
            path: None,
            dir: Default::default(),
            filename: Default::default(),
            file_version: None,
            disk_encoding: "UTF-8",
            new_file_counter: 0,
            language_override: None,
        };
        self.gen_untitled_name(&mut doc);

        // In the future this could use push_mut, but it's unstable right now. As usual.
        self.list.push(doc);
        Ok(self.list.last_mut().unwrap())
    }

    pub fn gen_untitled_name(&self, doc: &mut Document) {
        let mut new_file_counter = 0;
        for doc in &self.list {
            new_file_counter = new_file_counter.max(doc.new_file_counter);
        }
        new_file_counter += 1;

        doc.filename = format!("Untitled-{new_file_counter}.txt");
        doc.new_file_counter = new_file_counter;
    }

    pub fn add_file_path(&mut self, path: &Path) -> apperr::Result<&mut Document> {
        self.add_file(path, true, true)
    }

    pub fn reopen_recent(&mut self, path: &Path) -> apperr::Result<&mut Document> {
        self.add_file(path, false, true)
    }

    pub fn restore_file(&mut self, path: &Path) -> apperr::Result<&mut Document> {
        if !std::fs::metadata(path)?.is_file() {
            return Err(io::Error::other("The session path is not a regular file").into());
        }
        self.add_file(path, false, false)
    }

    fn add_file(
        &mut self,
        path: &Path,
        allow_new: bool,
        remember: bool,
    ) -> apperr::Result<&mut Document> {
        let mut file = match File::open(path) {
            Ok(file) => Some(file),
            Err(err) if allow_new && err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };

        let file_version =
            file.as_ref().map(|file| FileVersion::from_open_file(file, path)).transpose()?;
        let resolved = resolve_target(path).ok();
        let matches = |doc: &Document| {
            file_version.as_ref().is_some_and(|version| {
                doc.file_version.as_ref().is_some_and(|open| open.id == version.id)
            }) || doc.path.as_deref() == Some(path)
                || resolved.as_ref().is_some_and(|resolved| {
                    doc.path.as_deref().and_then(|path| resolve_target(path).ok()).as_ref()
                        == Some(resolved)
                })
        };
        if self.active().is_some_and(matches) || self.update_active(matches) {
            if remember && file.is_some() {
                self.remember_opened_file(path);
            }
            return Ok(self.active_mut().unwrap());
        }

        let buffer = Self::create_buffer()?;
        let disk_encoding = {
            let mut tb = buffer.borrow_mut();
            if let Some(file) = &mut file {
                tb.read_file(file, None)?;
            }
            tb.encoding()
        };

        let mut doc = Document {
            buffer,
            path: None,
            dir: None,
            filename: Default::default(),
            file_version,
            disk_encoding,
            new_file_counter: 0,
            language_override: None,
        };
        if remember && file.is_some() {
            self.remember_opened_file(path);
        }
        doc.set_path(path.to_owned());

        if let Some(active) = self.active()
            && active.path.is_none()
            && !active.buffer.borrow().is_dirty()
        {
            // If the current document is a pristine Untitled document with no
            // name and no ID, replace it with the new document.
            self.remove_active();
        }

        self.list.push(doc);
        Ok(self.list.last_mut().unwrap())
    }

    fn remember_opened_file(&mut self, path: &Path) {
        if path != Settings::borrow().path {
            self.recent_files.remember(path);
        }
    }

    pub fn reflow_all(&self) {
        for doc in &self.list {
            let mut tb = doc.buffer.borrow_mut();
            tb.reflow();
        }
    }

    pub fn save_as(&mut self, target: SaveTarget) -> apperr::Result<()> {
        let Some((active, others)) = self.list.split_last_mut() else {
            return Ok(());
        };
        if others.iter().any(|doc| {
            doc.path.as_ref() == Some(&target.path)
                || doc.path.as_deref().and_then(|path| resolve_target(path).ok()).as_ref()
                    == Some(&target.resolved)
                || target.version.as_ref().is_some_and(|version| {
                    doc.file_version.as_ref().is_some_and(|open| open.id == version.id)
                })
        }) {
            return Err(apperr::Error::AlreadyOpen);
        }
        active.save_to(target)
    }

    fn create_buffer() -> apperr::Result<RcTextBuffer> {
        let buffer = TextBuffer::new_rc(false)?;
        {
            let mut tb = buffer.borrow_mut();
            tb.set_insert_final_newline(!cfg!(windows)); // As mandated by POSIX.
            tb.set_margin_enabled(true);
            tb.set_line_highlight_enabled(true);
        }
        Ok(buffer)
    }
}

/// Parse a filename in the form of "filename:line:char".
/// Returns the filename and the [`Document::cursor_move_to_goto`] coordinates.
pub fn parse_filename_goto(path: &Path) -> (&Path, Option<Point>) {
    fn parse(s: &[u8]) -> Option<CoordType> {
        let (negative, digits) = match s {
            [b'-', rest @ ..] => (true, rest),
            _ => (false, s),
        };
        if digits.is_empty() {
            return None;
        }

        let mut num: CoordType = 0;
        for &b in digits {
            if !b.is_ascii_digit() {
                return None;
            }
            let digit = (b - b'0') as CoordType;
            num = num.checked_mul(10)?.checked_add(digit)?;
        }
        Some(if negative { -num } else { num })
    }

    fn find_colon_rev(bytes: &[u8], offset: usize) -> Option<usize> {
        (0..offset.min(bytes.len())).rev().find(|&i| bytes[i] == b':')
    }

    let bytes = path.as_os_str().as_encoded_bytes();
    let colend = match find_colon_rev(bytes, bytes.len()) {
        // Reject filenames that would result in an empty filename after stripping off the :line:char suffix.
        // For instance, a filename like ":123:456" will not be processed by this function.
        Some(colend) if colend > 0 => colend,
        _ => return (path, None),
    };

    let last = match parse(&bytes[colend + 1..]) {
        Some(last) => last,
        None => return (path, None),
    };
    let mut len = colend;
    let mut goto = Point { x: 1, y: last };

    // Counting backwards is only supported for lines,
    // so a negative `last` rules out a char position.
    if last >= 0
        && let Some(colbeg) = find_colon_rev(bytes, colend)
        // Same here: Don't allow empty filenames.
        && colbeg != 0
        && let Some(first) = parse(&bytes[colbeg + 1..colend])
    {
        len = colbeg;
        goto = Point { x: last, y: first };
    }

    // Strip off the :line:char suffix.
    let path = &bytes[..len];
    let path = unsafe { OsStr::from_encoded_bytes_unchecked(path) };
    let path = Path::new(path);
    (path, Some(goto))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_as_refuses_destination_open_in_another_document() {
        use std::fs;

        use crate::file_save::tests::TestDir;

        let dir = TestDir::new();
        let path = dir.0.join("open.txt");
        fs::write(&path, b"other document").unwrap();

        let mut manager = DocumentManager::default();
        manager.add_untitled().unwrap().path = Some(path.clone());
        manager.add_untitled().unwrap();
        let result = manager.save_as(SaveTarget::inspect(&path).unwrap());
        assert!(matches!(result, Err(apperr::Error::AlreadyOpen)));
        assert_eq!(fs::read(&path).unwrap(), b"other document");
        assert!(manager.active().unwrap().path.is_none());
    }

    #[test]
    fn regular_save_detects_external_change_and_keeps_edits_dirty() {
        use std::fs;

        use crate::file_save::tests::TestDir;

        let dir = TestDir::new();
        let path = dir.0.join("notes.txt");
        let mut manager = DocumentManager::default();
        let doc = manager.add_untitled().unwrap();
        doc.buffer.borrow_mut().write_raw(b"first save");
        doc.save_to(SaveTarget::inspect(&path).unwrap()).unwrap();
        doc.buffer.borrow_mut().write_raw(b"second save");
        doc.save().unwrap();

        fs::write(&path, b"external changes").unwrap();
        doc.buffer.borrow_mut().write_raw(b"unsaved edit");
        assert!(matches!(doc.save(), Err(apperr::Error::FileChanged)));
        assert!(doc.buffer.borrow().is_dirty());
        assert_eq!(fs::read(&path).unwrap(), b"external changes");
    }

    #[test]
    fn test_parse_last_numbers() {
        fn parse(s: &str) -> (&str, Option<Point>) {
            let (p, g) = parse_filename_goto(Path::new(s));
            (p.to_str().unwrap(), g)
        }

        assert_eq!(parse("123"), ("123", None));
        assert_eq!(parse("abc"), ("abc", None));
        assert_eq!(parse(":123"), (":123", None));
        assert_eq!(parse("abc:123"), ("abc", Some(Point { x: 1, y: 123 })));
        assert_eq!(parse("45:123"), ("45", Some(Point { x: 1, y: 123 })));
        assert_eq!(parse(":45:123"), (":45", Some(Point { x: 1, y: 123 })));
        assert_eq!(parse("abc:45:123"), ("abc", Some(Point { x: 123, y: 45 })));
        assert_eq!(parse("abc:def:123"), ("abc:def", Some(Point { x: 1, y: 123 })));
        assert_eq!(parse("1:2:3"), ("1", Some(Point { x: 3, y: 2 })));
        assert_eq!(parse("::3"), (":", Some(Point { x: 1, y: 3 })));
        assert_eq!(parse("1::3"), ("1:", Some(Point { x: 1, y: 3 })));
        assert_eq!(parse(""), ("", None));
        assert_eq!(parse(":"), (":", None));
        assert_eq!(parse("::"), ("::", None));
        assert_eq!(parse("a:1"), ("a", Some(Point { x: 1, y: 1 })));
        assert_eq!(parse("1:a"), ("1:a", None));
        assert_eq!(parse("file.txt:10"), ("file.txt", Some(Point { x: 1, y: 10 })));
        assert_eq!(parse("file.txt:10:5"), ("file.txt", Some(Point { x: 5, y: 10 })));
        assert_eq!(parse("file.txt:-1"), ("file.txt", Some(Point { x: 1, y: -1 })));
        assert_eq!(parse("file.txt:-10:5"), ("file.txt", Some(Point { x: 5, y: -10 })));
        assert_eq!(parse("file.txt:10:-5"), ("file.txt:10", Some(Point { x: 1, y: -5 })));
        assert_eq!(parse("file.txt:-"), ("file.txt:-", None));
    }
}
