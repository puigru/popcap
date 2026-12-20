//! In-memory file system holding the game folder and files the game writes.

use std::collections::{BTreeMap, BTreeSet};

pub const GAME_ROOT: &str = "C:\\Games";

#[derive(Default)]
pub struct Vfs {
    /// normalised lower-case path -> (display path, data)
    pub files: BTreeMap<String, (String, Vec<u8>)>,
    pub dirs: BTreeSet<String>,
    pub cwd: String,
    pub game_dir: String,
    pub dirty: BTreeSet<String>,
    /// Files whose contents live in guest memory instead (host address, length):
    /// a read-only file mapping holds a copy anyway, so the file is not kept twice.
    backed: std::collections::HashMap<String, (usize, usize)>,
}

pub struct OpenFile {
    pub key: String,
    pub pos: u64,
    pub write: bool,
    pub console: bool,
}

pub struct FindState {
    pub entries: Vec<(String, bool, u64)>,
    pub next: usize,
}

fn key(p: &str) -> String {
    p.to_lowercase()
}

impl Vfs {
    pub fn new(game_dir_name: &str) -> Vfs {
        let mut v = Vfs::default();
        v.game_dir = format!("{GAME_ROOT}\\{game_dir_name}");
        v.cwd = v.game_dir.clone();
        for d in ["C:", "C:\\WINDOWS", "C:\\WINDOWS\\system32", GAME_ROOT, "C:\\Documents and Settings", "C:\\Documents and Settings\\All Users",
            "C:\\Documents and Settings\\All Users\\Application Data", "C:\\ProgramData"] {
            v.dirs.insert(key(d));
        }
        let g = v.game_dir.clone();
        v.mkdirs(&g);
        v
    }

    /// Absolute, normalised Windows path.
    pub fn resolve(&self, path: &str) -> String {
        let p = path.replace('/', "\\");
        let abs = if p.len() >= 2 && p.as_bytes()[1] == b':' {
            if p.len() == 2 || p.as_bytes()[2] != b'\\' {
                // drive-relative ("C:." from _getdcwd, "C:file"): against the
                // current directory on that drive, else the drive's root
                let rest = &p[2..];
                if self.cwd.get(..1).is_some_and(|d| d.eq_ignore_ascii_case(&p[..1])) {
                    format!("{}\\{rest}", self.cwd)
                } else {
                    format!("{}\\{rest}", &p[..2])
                }
            } else {
                p
            }
        } else if let Some(rest) = p.strip_prefix('\\') {
            format!("C:\\{rest}")
        } else {
            format!("{}\\{}", self.cwd, p)
        };
        let mut parts: Vec<&str> = Vec::new();
        for (i, c) in abs.split('\\').enumerate() {
            match c {
                "" if i > 0 => {}
                "." => {}
                ".." => {
                    if parts.len() > 1 {
                        parts.pop();
                    }
                }
                _ => parts.push(c),
            }
        }
        let mut s = parts.join("\\");
        if s.len() == 2 {
            s.push('\\');
        }
        let mut chars: Vec<char> = s.chars().collect();
        chars[0] = chars[0].to_ascii_uppercase();
        chars.into_iter().collect()
    }

    pub fn add_file(&mut self, path: &str, data: Vec<u8>) {
        let p = self.resolve(path);
        if let Some((parent, _)) = p.rsplit_once('\\') {
            self.mkdirs(parent);
        }
        self.backed.remove(&key(&p));
        self.files.insert(key(&p), (p, data));
    }

    pub fn mkdirs(&mut self, path: &str) {
        let p = self.resolve(path);
        let mut cur = String::new();
        for part in p.split('\\') {
            if !cur.is_empty() {
                cur.push('\\');
            }
            cur.push_str(part);
            self.dirs.insert(key(&cur));
        }
    }

    pub fn exists_file(&self, path: &str) -> bool {
        self.files.contains_key(&key(&self.resolve(path)))
    }
    pub fn exists_dir(&self, path: &str) -> bool {
        let p = self.resolve(path);
        self.dirs.contains(&key(p.trim_end_matches('\\'))) || self.dirs.contains(&key(&p))
    }
    pub fn data(&self, k: &str) -> Option<&[u8]> {
        if let Some(&(p, n)) = self.backed.get(k) {
            // guest memory is never freed while the process runs
            return Some(unsafe { std::slice::from_raw_parts(p as *const u8, n) });
        }
        self.files.get(k).map(|(_, d)| d.as_slice())
    }
    pub fn data_mut(&mut self, k: &str) -> Option<&mut Vec<u8>> {
        if let Some((p, n)) = self.backed.remove(k) {
            let copy = unsafe { std::slice::from_raw_parts(p as *const u8, n) }.to_vec();
            if let Some((_, d)) = self.files.get_mut(k) {
                *d = copy;
            }
        }
        self.files.get_mut(k).map(|(_, d)| d)
    }
    /// From now on the file's contents are the "len" bytes at host address "at"
    /// (a read-only view of it in guest memory); its own copy is dropped.
    pub fn back_with(&mut self, k: &str, at: *const u8, len: usize) {
        if let Some((_, d)) = self.files.get_mut(k) {
            if d.len() == len {
                *d = Vec::new();
                self.backed.insert(k.to_string(), (at as usize, len));
            }
        }
    }
    pub fn file_key(&self, path: &str) -> String {
        key(&self.resolve(path))
    }
    pub fn create(&mut self, path: &str, truncate: bool) -> String {
        let p = self.resolve(path);
        let k = key(&p);
        if truncate || !self.files.contains_key(&k) {
            self.backed.remove(&k);
            self.files.insert(k.clone(), (p, Vec::new()));
        }
        k
    }
    pub fn remove(&mut self, path: &str) -> bool {
        let k = key(&self.resolve(path));
        self.dirty.insert(k.clone());
        self.backed.remove(&k);
        self.files.remove(&k).is_some()
    }

    /// Look for a DLL next to the game executable.
    pub fn read_module_file(&self, dll: &str) -> Option<(String, Vec<u8>)> {
        let name = dll.rsplit(['\\', '/']).next().unwrap_or(dll);
        let p = format!("{}\\{}", self.game_dir, name);
        let k = key(&p);
        let display = self.files.get(&k)?.0.clone();
        self.data(&k).map(|v| (display, v.to_vec()))
    }

    /// Directory listing for FindFirstFile: entries of "dir" matching the wildcard.
    pub fn find(&self, pattern: &str) -> Vec<(String, bool, u64)> {
        let p = self.resolve(pattern);
        let (dir, pat) = match p.rsplit_once('\\') {
            Some((d, f)) => (d.to_string(), f.to_string()),
            None => (p.clone(), "*".to_string()),
        };
        let dk = key(&dir);
        let prefix = format!("{dk}\\");
        let mut out: Vec<(String, bool, u64)> = Vec::new();
        for d in self.dirs.range(prefix.clone()..) {
            if !d.starts_with(&prefix) {
                break;
            }
            let rest = &d[prefix.len()..];
            if !rest.contains('\\') && wildcard(&pat.to_lowercase(), rest) {
                out.push((rest.to_string(), true, 0));
            }
        }
        for (k, (disp, _)) in self.files.range(prefix.clone()..) {
            if !k.starts_with(&prefix) {
                break;
            }
            let rest = &k[prefix.len()..];
            if !rest.contains('\\') && wildcard(&pat.to_lowercase(), rest) {
                let name = disp.rsplit('\\').next().unwrap_or(rest).to_string();
                out.push((name, false, self.data(k).map_or(0, |d| d.len()) as u64));
            }
        }
        out
    }
}

pub fn wildcard(pat: &str, s: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = s.chars().collect();
    fn rec(p: &[char], t: &[char]) -> bool {
        match (p.first(), t.first()) {
            (None, None) => true,
            (Some('*'), _) => rec(&p[1..], t) || (!t.is_empty() && rec(p, &t[1..])),
            (Some('?'), Some(_)) => rec(&p[1..], &t[1..]),
            (Some(a), Some(b)) => a == b && rec(&p[1..], &t[1..]),
            _ => p == ['*', '.', '*'] || p.iter().all(|&c| c == '*'),
        }
    }
    pat == "*.*" || rec(&p, &t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_relative_paths_use_the_current_directory() {
        let v = Vfs::new("Game");
        let cwd = v.cwd.clone();
        assert_eq!(v.resolve("C:."), cwd);
        assert_eq!(v.resolve("c:images\\a.swf"), format!("{cwd}\\images\\a.swf"));
        assert_eq!(v.resolve("D:x"), "D:\\x");
        assert_eq!(v.resolve("C:\\WINDOWS\\..\\a"), "C:\\a");
        assert_eq!(v.resolve(".\\b"), format!("{cwd}\\b"));
    }
}
