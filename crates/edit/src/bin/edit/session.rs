use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use edit::buffer::TextBufferCell;
use edit::helpers::Point;

use crate::apperr;
use crate::documents::{Document, DocumentManager};
use crate::recent_files::{decode_paths, write_path, write_private_storage};
use crate::settings::config_dir;

const SESSION_LIMIT: usize = 1024 * 1024;
const FORMAT: &str = "rustyedit-session-v1";

struct ExitDocument {
    buffer: Weak<TextBufferCell>,
    saved: Option<(PathBuf, Point)>,
}

impl ExitDocument {
    fn capture(doc: &Document) -> Self {
        Self { buffer: Rc::downgrade(&doc.buffer), saved: saved_position(doc) }
    }
}

pub struct ExitSession(Vec<ExitDocument>);

impl ExitSession {
    pub fn capture(documents: &DocumentManager) -> Self {
        Self(documents.iter().map(ExitDocument::capture).collect())
    }

    pub fn remember(&mut self, doc: &Document) {
        let snapshot = ExitDocument::capture(doc);
        if let Some(entry) = self.0.iter_mut().find(|entry| entry.buffer.ptr_eq(&snapshot.buffer)) {
            entry.saved = snapshot.saved;
        } else {
            self.0.push(snapshot);
        }
    }

    pub fn save(self) -> apperr::Result<()> {
        let entries: Vec<_> = self.0.into_iter().filter_map(|doc| doc.saved).collect();
        if entries.is_empty() {
            return Ok(());
        }
        Session(entries).save()
    }
}

fn saved_position(doc: &Document) -> Option<(PathBuf, Point)> {
    let path = doc.saved_path()?;
    path.is_absolute().then(|| (path.to_owned(), doc.buffer.borrow().cursor_logical_pos()))
}

pub struct Session(Vec<(PathBuf, Point)>);

impl Session {
    fn save(&self) -> apperr::Result<()> {
        let Some(path) = storage_path() else {
            return Ok(());
        };
        write_private_storage(&path, &self.encode()?)?;
        Ok(())
    }

    pub fn restore(documents: &mut DocumentManager) -> apperr::Result<()> {
        let Some(path) = storage_path() else {
            return Ok(());
        };
        let file = match File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        let mut bytes = Vec::new();
        file.take((SESSION_LIMIT + 1) as u64).read_to_end(&mut bytes)?;
        Self::decode(&bytes)?.restore_documents(documents)
    }

    fn restore_documents(self, documents: &mut DocumentManager) -> apperr::Result<()> {
        let mut failure = None;
        for (path, cursor) in self.0 {
            match documents.restore_file(&path) {
                Ok(doc) => {
                    let mut buffer = doc.buffer.borrow_mut();
                    if !buffer.is_dirty() {
                        buffer.cursor_move_to_logical(cursor);
                    }
                }
                Err(apperr::Error::Io(err)) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    failure.get_or_insert(err);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn encode(&self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        write_path(&mut bytes, Path::new(FORMAT))?;
        for (path, cursor) in &self.0 {
            write_path(&mut bytes, path)?;
            write_path(&mut bytes, Path::new(&format!("{},{}", cursor.x, cursor.y)))?;
            if bytes.len() > SESSION_LIMIT {
                return Err(invalid_session());
            }
        }
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() > SESSION_LIMIT {
            return Err(invalid_session());
        }
        if cfg!(windows) && !bytes.len().is_multiple_of(2) {
            return Err(invalid_session());
        }
        let mut fields = decode_paths(bytes, usize::MAX);
        if fields.next().as_deref() != Some(FORMAT.as_ref()) {
            return Err(invalid_session());
        }
        let mut entries = Vec::new();
        while let Some(path) = fields.next() {
            if path.is_empty() {
                return if fields.next().is_none() {
                    Ok(Self(entries))
                } else {
                    Err(invalid_session())
                };
            }
            let position = fields.next().ok_or_else(invalid_session)?;
            let path = PathBuf::from(path);
            let position = position.to_str().and_then(|value| value.split_once(','));
            let Some((x, y)) = position else { return Err(invalid_session()) };
            let cursor = Point {
                x: x.parse().map_err(|_| invalid_session())?,
                y: y.parse().map_err(|_| invalid_session())?,
            };
            if !path.is_absolute() || cursor.x < 0 || cursor.y < 0 {
                return Err(invalid_session());
            }
            entries.push((path, cursor));
        }
        Err(invalid_session())
    }
}

fn storage_path() -> Option<PathBuf> {
    Some(config_dir()?.join("session-v1"))
}

fn invalid_session() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid or oversized RustyEdit session")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::file_save::SaveTarget;
    use crate::file_save::tests::TestDir;

    #[test]
    fn restores_order_and_positions_and_skips_a_missing_file() {
        let dir = TestDir::new();
        let first = dir.0.join("first.txt");
        let last = dir.0.join("last.txt");
        fs::write(&first, "first\nsecond\n").unwrap();
        fs::write(&last, "last line\n").unwrap();

        let session = Session(vec![
            (first.clone(), Point { x: 2, y: 1 }),
            (dir.0.join("missing.txt"), Point::default()),
            (last.clone(), Point { x: 4, y: 0 }),
        ]);
        let bytes = session.encode().unwrap();
        assert!(Session::decode(&bytes[..bytes.len() - 1]).is_err());
        let mut documents = DocumentManager::default();
        Session::decode(&bytes).unwrap().restore_documents(&mut documents).unwrap();
        let open: Vec<_> = documents.iter().collect();
        assert_eq!(open.len(), 2);
        assert_eq!(open[0].path.as_ref(), Some(&first));
        assert_eq!(open[0].buffer.borrow().cursor_logical_pos(), Point { x: 2, y: 1 });
        assert_eq!(documents.active().unwrap().path.as_ref(), Some(&last));
        assert_eq!(open[1].buffer.borrow().cursor_logical_pos(), Point { x: 4, y: 0 });
    }

    #[test]
    fn captures_a_file_saved_during_exit() {
        let dir = TestDir::new();
        let path = dir.0.join("saved.txt");
        let mut documents = DocumentManager::default();
        documents.add_untitled().unwrap().buffer.borrow_mut().write_raw(b"draft");
        let mut session = ExitSession::capture(&documents);
        assert!(session.0[0].saved.is_none());
        documents.save_as(SaveTarget::inspect(&path).unwrap()).unwrap();
        session.remember(documents.active().unwrap());
        assert_eq!(session.0.len(), 1);
        assert_eq!(session.0[0].saved.as_ref().map(|(path, _)| path), Some(&path));
    }
}
