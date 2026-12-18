use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use popcap_installer::{Error, Installer};
use sha2::{Digest, Sha256};

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn usage() -> ExitCode {
    eprintln!(
        "usage:\n  popcap extract INSTALLER OUTDIR\n  popcap info INSTALLER\n  popcap survey INSTALLER...   (one JSON line per installer: kind, exe sha256, file hashes)\n  popcap index-tar TAR > index.json\n  popcap catalog INDEX.json SURVEY.jsonl > catalog.json"
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("extract") if args.len() == 3 => extract(Path::new(&args[1]), Path::new(&args[2])),
        Some("info") if args.len() == 2 => info(Path::new(&args[1])),
        Some("survey") if args.len() >= 2 => survey(&args[1..]),
        Some("index-tar") if args.len() == 2 => index_tar(Path::new(&args[1])),
        Some("catalog") if args.len() == 3 => catalog(Path::new(&args[1]), Path::new(&args[2])),
        _ => return usage(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

type R = Result<(), Box<dyn std::error::Error>>;

/// The web app's catalog: every two-stage installer with its byte range inside
/// the archive.org tar and the hashes the browser verifies after downloading.
fn catalog(index: &Path, survey: &Path) -> R {
    let index: serde_json::Value = serde_json::from_slice(&fs::read(index)?)?;
    let mut by_name = std::collections::HashMap::new();
    for line in fs::read_to_string(survey)?.lines() {
        let v: serde_json::Value = serde_json::from_str(line)?;
        by_name.insert(v["installer"].as_str().unwrap_or_default().to_string(), v);
    }
    let mut games = Vec::new();
    for e in index["entries"].as_array().ok_or("bad index")? {
        let name = e["name"].as_str().unwrap_or_default();
        let Some(s) = by_name.get(name) else { continue };
        if s["kind"] != "two-stage" {
            continue;
        }
        games.push(serde_json::json!({
            "installer": name,
            "game_dir": s["game_dir"], "game_exe": s["game_exe"], "exe_sha256": s["exe_sha256"],
            "offset": e["offset"], "size": e["size"], "md5": e["md5"], "sha256": e["sha256"],
        }));
    }
    println!("{}", serde_json::to_string_pretty(&serde_json::json!({
        "item": "PopCap-Games", "tar": "PopCap.tar", "tar_size": index["tar_size"], "installers": games,
    }))?);
    Ok(())
}

fn extract(installer: &Path, out: &Path) -> R {
    let data = fs::read(installer)?;
    let inst = Installer::parse(&data)?;
    let game = inst.extract(false)?;
    for f in &game.files {
        let p: PathBuf = out.join(&f.path);
        fs::create_dir_all(p.parent().unwrap())?;
        fs::write(&p, &f.data)?;
    }
    println!(
        "{} -> {} ({} files, {} {} bytes, sha256 {}, {} chunks)",
        installer.display(),
        out.display(),
        game.files.len(),
        game.layout.game_exe,
        game.files.iter().find(|f| f.path == game.layout.game_exe).map_or(0, |f| f.data.len()),
        hex(&game.exe_sha256),
        game.chunks
    );
    Ok(())
}

fn info(installer: &Path) -> R {
    let data = fs::read(installer)?;
    let inst = Installer::parse(&data)?;
    let l = inst.layout()?;
    println!("{l:#?}");
    Ok(())
}

/// One JSON line per installer, used to compare with the Python implementation.
fn survey(paths: &[String]) -> R {
    for p in paths {
        let name = Path::new(p).file_name().unwrap().to_string_lossy().to_string();
        let data = fs::read(p)?;
        let line = match Installer::parse(&data).and_then(|i| i.extract(true)) {
            Ok(g) => {
                let files: serde_json::Map<String, serde_json::Value> = g
                    .files
                    .iter()
                    .map(|f| (f.path.clone(), hex(&Sha256::digest(&f.data)).into()))
                    .collect();
                serde_json::json!({
                    "installer": name,
                    "kind": if g.layout.stage2_name.is_some() { "two-stage" } else { "single-stage" },
                    "game_dir": g.layout.game_dir,
                    "game_exe": g.layout.game_exe,
                    "exe_sha256": hex(&g.exe_sha256),
                    "chunks": g.chunks,
                    "files": files,
                })
            }
            Err(e) => serde_json::json!({
                "installer": name,
                "kind": match e { Error::Format(_) => "unsupported", _ => "error" },
                "error": e.to_string(),
            }),
        };
        println!("{line}");
    }
    Ok(())
}

/// Walk a ustar archive and print (name, offset, size, md5, sha256) for every member.
fn index_tar(tar: &Path) -> R {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(tar)?;
    let total = f.metadata()?.len();
    let mut entries = Vec::new();
    let mut pos = 0u64;
    let mut hdr = [0u8; 512];
    while pos + 512 <= total {
        f.seek(SeekFrom::Start(pos))?;
        f.read_exact(&mut hdr)?;
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let field = |a: usize, b: usize| String::from_utf8_lossy(&hdr[a..b]).trim_end_matches('\0').trim().to_string();
        let name = field(0, 100);
        let size = u64::from_str_radix(&field(124, 136), 8)?;
        let data_at = pos + 512;
        let mut md5 = md5::Md5::new();
        let mut sha = Sha256::new();
        let mut left = size;
        let mut buf = vec![0u8; 1 << 20];
        while left > 0 {
            let n = left.min(buf.len() as u64) as usize;
            f.read_exact(&mut buf[..n])?;
            md5.update(&buf[..n]);
            sha.update(&buf[..n]);
            left -= n as u64;
        }
        if hdr[156] == b'0' || hdr[156] == 0 {
            entries.push(serde_json::json!({
                "name": name, "offset": data_at, "size": size,
                "md5": hex(&md5.finalize()), "sha256": hex(&sha.finalize()),
            }));
        }
        pos = data_at + size.div_ceil(512) * 512;
    }
    println!("{}", serde_json::to_string_pretty(&serde_json::json!({"tar_size": total, "entries": entries}))?);
    Ok(())
}
