//! The file picker: one folder at a time, `..` first, then folders, then files.

use std::path::{Path, PathBuf};
use std::{fs, io};

use ratatui::widgets::ListState;

pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    /// Same form as an item (`input::resolve`), to show and toggle selection; empty for `..`.
    pub canon: String,
    pub is_dir: bool,
    pub size: u64,
}

impl Entry {
    pub fn is_parent(&self) -> bool {
        self.canon.is_empty()
    }
}

/// The entries of `dir`, sorted case-insensitively; dotfiles only if `hidden`. Entries that
/// cannot be resolved (broken symlinks) are skipped.
pub fn read_entries(dir: &Path, hidden: bool) -> io::Result<Vec<Entry>> {
    let mut v: Vec<Entry> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !hidden && name.starts_with('.') {
                return None;
            }
            let path = e.path();
            let meta = fs::metadata(&path).ok()?;
            let canon = fs::canonicalize(&path).ok()?.display().to_string();
            Some(Entry {
                name,
                path,
                canon,
                is_dir: meta.is_dir(),
                size: meta.len(),
            })
        })
        .collect();
    v.sort_by_key(|e| (!e.is_dir, e.name.to_lowercase()));
    if let Some(p) = dir.parent() {
        let up = Entry {
            name: "..".into(),
            path: p.into(),
            canon: String::new(),
            is_dir: true,
            size: 0,
        };
        v.insert(0, up);
    }
    Ok(v)
}

pub struct Browser {
    pub dir: PathBuf,
    pub entries: Vec<Entry>,
    pub state: ListState,
    pub hidden: bool,
    /// Why the last move failed; the browser then stays where it was.
    pub error: Option<String>,
}

impl Browser {
    pub fn open(dir: PathBuf) -> Browser {
        let mut b = Browser {
            dir: dir.clone(),
            entries: Vec::new(),
            state: ListState::default(),
            hidden: false,
            error: None,
        };
        b.cd(dir);
        b
    }

    /// Moves to `dir`, highlighting the folder we came from.
    pub fn cd(&mut self, dir: PathBuf) {
        match read_entries(&dir, self.hidden) {
            Ok(entries) => {
                let from = entries
                    .iter()
                    .position(|e| e.path == self.dir && !e.is_parent());
                self.state.select(Some(from.unwrap_or(0)));
                (self.entries, self.dir, self.error) = (entries, dir, None);
            }
            Err(e) => self.error = Some(format!(" {}: {e} ", dir.display())),
        }
    }

    pub fn up(&mut self) {
        if let Some(p) = self.dir.parent() {
            self.cd(p.to_path_buf());
        }
    }

    pub fn toggle_hidden(&mut self) {
        self.hidden = !self.hidden;
        self.cd(self.dir.clone());
    }

    pub fn selected(&self) -> Option<&Entry> {
        self.state.selected().and_then(|i| self.entries.get(i))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// alpha/, Zeta/, Alpha.md, beta.txt, .hidden and a broken symlink.
    fn tree() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir(root.join("alpha")).unwrap();
        fs::create_dir(root.join("Zeta")).unwrap();
        fs::write(root.join("Alpha.md"), "12345").unwrap();
        fs::write(root.join("beta.txt"), "").unwrap();
        fs::write(root.join(".hidden"), "").unwrap();
        symlink(root.join("nowhere"), root.join("broken")).unwrap();
        (tmp, root)
    }

    fn names(b: &Browser) -> Vec<&str> {
        b.entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn lists_parent_then_folders_then_files() {
        let (_tmp, root) = tree();
        let b = Browser::open(root.clone());
        assert_eq!(names(&b), ["..", "alpha", "Zeta", "Alpha.md", "beta.txt"]);
        assert!(b.entries[0].is_parent());
        let md = &b.entries[3];
        assert_eq!((md.size, md.is_dir), (5, false));
        assert_eq!(md.canon, root.join("Alpha.md").display().to_string());
    }

    #[test]
    fn shows_dotfiles_on_request() {
        let (_tmp, root) = tree();
        let mut b = Browser::open(root);
        b.toggle_hidden();
        assert_eq!(
            names(&b),
            ["..", "alpha", "Zeta", ".hidden", "Alpha.md", "beta.txt"]
        );
    }

    #[test]
    fn going_up_highlights_the_folder_left() {
        let (_tmp, root) = tree();
        let mut b = Browser::open(root.join("Zeta"));
        assert_eq!(names(&b), [".."]);
        b.up();
        assert_eq!(b.dir, root);
        assert_eq!(b.selected().unwrap().name, "Zeta");
    }

    #[test]
    fn failed_move_stays_put_and_says_why() {
        let (_tmp, root) = tree();
        let mut b = Browser::open(root.clone());
        b.cd(root.join("missing"));
        assert_eq!(b.dir, root);
        assert_eq!(b.entries.len(), 5);
        assert!(b.error.as_deref().unwrap().contains("missing"));
    }

    #[test]
    fn root_has_no_parent_entry() {
        let b = Browser::open("/".into());
        assert!(b.error.is_none());
        assert!(!b.entries.iter().any(Entry::is_parent));
    }
}
