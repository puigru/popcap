//! Installer layout: overlay, cabinet, cfg/defines.xml and the game folder.

use std::collections::BTreeMap;

use crate::cabinet::{self, CabFile};
use crate::pe::{overlay_offset, u32_at};
use crate::stage2;
use crate::{Error, Result};

const PREFIX_VERSION: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallerKind {
    /// Launcher plus encrypted .dat (what this project targets).
    TwoStage,
    /// The game executable is stored directly.
    SingleStage,
}

#[derive(Clone, Debug)]
pub struct GameLayout {
    pub game_name: Option<String>,
    pub game_dir: String,
    /// File name of the game executable (the launcher for two-stage installers).
    pub game_exe: String,
    /// Name of the second-stage .dat, if this is a two-stage installer.
    pub stage2_name: Option<String>,
    /// Paths relative to the game folder.
    pub files: Vec<String>,
}

impl GameLayout {
    pub fn kind(&self) -> InstallerKind {
        if self.stage2_name.is_some() { InstallerKind::TwoStage } else { InstallerKind::SingleStage }
    }
}

#[derive(Clone, Debug)]
pub struct ExtractedFile {
    pub path: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct ExtractedGame {
    pub layout: GameLayout,
    pub files: Vec<ExtractedFile>,
    pub exe_sha256: [u8; 32],
    pub chunks: usize,
}

pub struct Installer<'a> {
    pub cab: &'a [u8],
    pub overlay: usize,
    names: Vec<String>,
}

fn expand(defines: &BTreeMap<String, String>, value: &str) -> String {
    let mut s = value.to_string();
    for _ in 0..8 {
        let mut out = String::new();
        let mut rest = s.as_str();
        let mut changed = false;
        while let Some(start) = rest.find('%') {
            out.push_str(&rest[..start]);
            let after = &rest[start + 1..];
            match after.find('%') {
                Some(end) if after[..end].chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && end > 0 => {
                    let key = &after[..end];
                    match defines.get(key) {
                        Some(v) => {
                            out.push_str(v);
                            changed = true;
                        }
                        None => {
                            out.push('%');
                            out.push_str(key);
                            out.push('%');
                        }
                    }
                    rest = &after[end + 1..];
                }
                _ => {
                    out.push('%');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        s = out;
        if !changed {
            break;
        }
    }
    s
}

/// Values of <tag>...</tag>; tolerant of the hand-edited, sometimes malformed cfg XML.
fn tag_values(xml: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(a) = rest.find(&open) {
        let after = &rest[a + open.len()..];
        let Some(b) = after.find(&close) else { break };
        out.push(unescape(after[..b].trim()));
        rest = &after[b + close.len()..];
    }
    out
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&apos;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

fn parse_defines(xml: &str) -> BTreeMap<String, String> {
    let mut raw = BTreeMap::new();
    let mut rest = xml;
    while let Some(a) = rest.find("<Name>") {
        let after = &rest[a + 6..];
        let Some(b) = after.find("</Name>") else { break };
        let name = after[..b].trim().to_string();
        let tail = &after[b + 7..];
        let trimmed = tail.trim_start();
        if let Some(v) = trimmed.strip_prefix("<Value>") {
            if let Some(e) = v.find("</Value>") {
                raw.insert(name, unescape(v[..e].trim()));
            }
        }
        rest = tail;
    }
    let expanded: BTreeMap<String, String> = raw.iter().map(|(k, v)| (k.clone(), expand(&raw, v))).collect();
    expanded.iter().map(|(k, v)| (k.clone(), expand(&expanded, v))).collect()
}

fn text(data: &[u8]) -> String {
    match std::str::from_utf8(data) {
        Ok(s) => s.trim_start_matches('\u{feff}').to_string(),
        Err(_) => data.iter().map(|&b| b as char).collect(),
    }
}

fn windows_file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

impl<'a> Installer<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        let overlay = overlay_offset(data)?;
        let prefix_ok = u32_at(data, overlay) == Some(overlay as u32)
            && u32_at(data, overlay + 4) == Some(PREFIX_VERSION)
            && data.get(overlay + 8..overlay + 12) == Some(b"MSCF");
        if !prefix_ok {
            return Err(Error::Format("no PopCap CAB payload after the installer stub".into()));
        }
        let cab_at = overlay + 8;
        let cab_size = u32_at(data, cab_at + 8).unwrap() as usize;
        let cab = data
            .get(cab_at..cab_at + cab_size)
            .ok_or_else(|| Error::Format("cabinet is truncated".into()))?;
        let names = cabinet::list(cab)?;
        Ok(Installer { cab, overlay, names })
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }

    fn read_one(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let lower = name.to_lowercase();
        let Some(real) = self.names.iter().find(|n| n.to_lowercase() == lower) else { return Ok(None) };
        let real = real.clone();
        Ok(cabinet::read(self.cab, |n| n == real)?.into_iter().next().map(|f| f.data))
    }

    pub fn defines(&self) -> Result<BTreeMap<String, String>> {
        let xml = self.read_one("cfg/defines.xml")?.ok_or_else(|| Error::Format("cfg/defines.xml missing".into()))?;
        Ok(parse_defines(&text(&xml)))
    }

    pub fn layout(&self) -> Result<GameLayout> {
        let defines = self.defines()?;
        let game_dir = match defines.get("GameDir").filter(|s| !s.is_empty()) {
            Some(d) => d.clone(),
            None => self.single_game_dir().ok_or_else(|| {
                Error::Format("no game folder and executable (content pack or add-on installer?)".into())
            })?,
        };
        let game_exe = match defines.get("GameExe").filter(|s| !s.is_empty()) {
            Some(e) => e.clone(),
            None => self.run_exe(&defines, &game_dir)?.ok_or_else(|| {
                Error::Format("no game folder and executable (content pack or add-on installer?)".into())
            })?,
        };
        let prefix = format!("files/{}/", game_dir).to_lowercase();
        let files: Vec<String> = self
            .names
            .iter()
            .filter(|n| n.to_lowercase().starts_with(&prefix))
            .map(|n| n[prefix.len()..].to_string())
            .collect();
        if files.is_empty() {
            return Err(Error::Format(format!("no files under files/{game_dir}/")));
        }
        let find = |name: &str| files.iter().find(|f| f.eq_ignore_ascii_case(name)).cloned();
        let exe = find(&game_exe).unwrap_or(game_exe.clone());
        let stem = exe.rsplit_once('.').map(|(s, _)| s).unwrap_or(&exe);
        let mut stage2_name = find(&format!("{stem}.dat"));
        if let Some(dat) = &stage2_name {
            let data = self.read_one(&format!("files/{game_dir}/{dat}"))?.unwrap_or_default();
            if !stage2::looks_like_stage2(&data) {
                stage2_name = None;
            }
        }
        Ok(GameLayout { game_name: defines.get("GameName").cloned(), game_dir, game_exe: exe, stage2_name, files })
    }

    fn single_game_dir(&self) -> Option<String> {
        let mut dirs: Vec<&str> =
            self.names.iter().filter_map(|n| n.strip_prefix("files/")).filter_map(|r| r.split_once('/')).map(|(d, _)| d).collect();
        dirs.sort();
        dirs.dedup();
        (dirs.len() == 1).then(|| dirs[0].to_string())
    }

    fn run_exe(&self, defines: &BTreeMap<String, String>, game_dir: &str) -> Result<Option<String>> {
        if let Some(xml) = self.read_one("cfg/install.xml")? {
            if let Some(run) = tag_values(&text(&xml), "RunExe").into_iter().find(|r| !r.is_empty()) {
                return Ok(Some(windows_file_name(&expand(defines, &run)).to_string()));
            }
        }
        let prefix = format!("files/{game_dir}/").to_lowercase();
        let exes: Vec<&String> = self
            .names
            .iter()
            .filter(|n| {
                let l = n.to_lowercase();
                l.starts_with(&prefix) && n.matches('/').count() == 2 && l.ends_with(".exe") && !l.contains("uninstall")
            })
            .collect();
        Ok((exes.len() == 1).then(|| windows_file_name(exes[0]).to_string()))
    }

    /// Extract the game folder.  For two-stage installers the decrypted second
    /// stage replaces the launcher under the launcher's name and the .dat is dropped.
    pub fn extract(&self, allow_single_stage: bool) -> Result<ExtractedGame> {
        let layout = self.layout()?;
        if layout.kind() != InstallerKind::TwoStage && !allow_single_stage {
            return Err(Error::NotTwoStage);
        }
        let prefix = format!("files/{}/", layout.game_dir).to_lowercase();
        let all: Vec<CabFile> = cabinet::read(self.cab, |n| n.to_lowercase().starts_with(&prefix))?;
        let mut files = Vec::with_capacity(all.len());
        let mut exe_bytes = None;
        let mut dat_bytes = None;
        for f in all {
            let rel = f.name[prefix.len()..].to_string();
            if rel.eq_ignore_ascii_case(&layout.game_exe) {
                exe_bytes = Some(f.data);
            } else if layout.stage2_name.as_deref().is_some_and(|d| rel.eq_ignore_ascii_case(d)) {
                dat_bytes = Some(f.data);
            } else {
                files.push(ExtractedFile { path: rel, data: f.data });
            }
        }
        let (exe, sha, chunks) = match dat_bytes {
            Some(dat) => {
                let p = stage2::decode(&dat)?;
                let n = p.chunks.len();
                (p.executable, p.sha256, n)
            }
            None => {
                use sha2::Digest;
                let e = exe_bytes.unwrap_or_default();
                let h: [u8; 32] = sha2::Sha256::digest(&e).into();
                (e, h, 0)
            }
        };
        files.push(ExtractedFile { path: layout.game_exe.clone(), data: exe });
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(ExtractedGame { layout, files, exe_sha256: sha, chunks })
    }
}
