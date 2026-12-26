//! The product kr was first written for was renamed from its old long name to Krill (2026-12-07).
//! The old name must not come back in any tracked path or file: raw bytes, gzip and zip members,
//! and base64 runs are all checked. The canaries build the old name at run time, so this file does
//! not contain it either.
#![allow(
    clippy::disallowed_methods,
    reason = "a test may start programs, and signal those it started"
)]

use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::read::{DeflateDecoder, GzDecoder};
use flate2::write::{DeflateEncoder, GzEncoder};
use regex::bytes::Regex;

fn old_name() -> Regex {
    Regex::new(&format!("(?i-u)krill[ _-]?{}{}", "pl", "ayer")).unwrap()
}

fn base64_run() -> Regex {
    Regex::new(r"(?-u)(?:[A-Za-z0-9+/]|\\/){16,}={0,2}").unwrap()
}

/// Every place the old name is found in `data`, described for the error message.
fn hits(data: &[u8], depth: u8) -> Vec<String> {
    let name = old_name();
    let mut found = Vec::new();
    if name.is_match(data) {
        found.push("content".to_string());
    }
    if depth == 0 {
        return found;
    }
    if data.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        if GzDecoder::new(data).read_to_end(&mut out).is_ok() {
            found.extend(
                hits(&out, depth - 1)
                    .into_iter()
                    .map(|h| format!("gzip {h}")),
            );
        }
    }
    found.extend(zip_hits(data, depth));
    for run in base64_run().find_iter(data) {
        let text = run.as_bytes().to_vec();
        let text: Vec<u8> = String::from_utf8_lossy(&text)
            .replace("\\/", "/")
            .into_bytes();
        let padded = [&text[..], &b"==="[..(4 - text.len() % 4) % 4]].concat();
        if let Ok(decoded) = STANDARD.decode(&padded) {
            found.extend(
                hits(&decoded, depth - 1)
                    .into_iter()
                    .map(|h| format!("base64 at byte {} {h}", run.start())),
            );
        }
    }
    found
}

/// Walks zip local file headers; checks member names and stored or deflated member content.
fn zip_hits(data: &[u8], depth: u8) -> Vec<String> {
    let mut found = Vec::new();
    let mut at = 0;
    while data.len() >= at + 30 && data[at..].starts_with(b"PK\x03\x04") {
        let u16_at = |o: usize| u16::from_le_bytes([data[at + o], data[at + o + 1]]) as usize;
        let size = u32::from_le_bytes(data[at + 18..at + 22].try_into().unwrap()) as usize;
        let (method, name_len, extra_len) = (u16_at(8), u16_at(26), u16_at(28));
        let name_start = at + 30;
        let body = name_start + name_len + extra_len;
        if data.len() < body + size {
            break;
        }
        let member = String::from_utf8_lossy(&data[name_start..name_start + name_len]);
        if old_name().is_match(member.as_bytes()) {
            found.push(format!("zip member name {member}"));
        }
        let raw = &data[body..body + size];
        let content = match method {
            0 => Some(raw.to_vec()),
            8 => {
                let mut out = Vec::new();
                DeflateDecoder::new(raw)
                    .read_to_end(&mut out)
                    .ok()
                    .map(|_| out)
            }
            _ => None,
        };
        if let Some(content) = content {
            found.extend(
                hits(&content, depth - 1)
                    .into_iter()
                    .map(|h| format!("zip member {member} {h}")),
            );
        }
        at = body + size;
    }
    found
}

fn check(path: &str, data: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    if old_name().is_match(path.as_bytes()) {
        found.push(format!("{path}: path"));
    }
    found.extend(hits(data, 3).into_iter().map(|h| format!("{path}: {h}")));
    found
}

#[test]
fn tracked_files_do_not_use_the_old_name() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["ls-files", "-z", "-co", "--exclude-standard"])
        .output()
        .unwrap();
    assert!(out.status.success(), "git ls-files failed");
    let files: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    assert!(files.len() > 100, "listed only {} files", files.len());
    let mut found = Vec::new();
    for rel in &files {
        let path = root.join(rel);
        let data = if path.is_symlink() {
            std::fs::read_link(&path)
                .unwrap()
                .to_string_lossy()
                .into_owned()
                .into_bytes()
        } else if path.is_file() {
            std::fs::read(&path).unwrap()
        } else {
            continue;
        };
        found.extend(check(rel, &data));
    }
    assert!(
        found.is_empty(),
        "the product is now called Krill; regenerate binaries with their scripts instead of editing bytes:\n{}",
        found.join("\n")
    );
}

fn deflated(data: &[u8]) -> Vec<u8> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn gzipped(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

/// A one-member zip, enough for the local-header walk.
fn zip(member: &str, content: &[u8], method: u16) -> Vec<u8> {
    let body = if method == 8 {
        deflated(content)
    } else {
        content.to_vec()
    };
    let mut out = b"PK\x03\x04".to_vec();
    out.extend([20, 0, 0, 0]);
    out.extend(method.to_le_bytes());
    out.extend([0; 8]);
    out.extend((body.len() as u32).to_le_bytes());
    out.extend((content.len() as u32).to_le_bytes());
    out.extend((member.len() as u16).to_le_bytes());
    out.extend([0, 0]);
    out.extend(member.as_bytes());
    out.extend(body);
    out
}

#[test]
fn canaries() {
    let old = ["Krill", "Player"].concat();
    let spellings = [
        old.clone(),
        old.to_lowercase(),
        old.to_uppercase(),
        ["Krill", " ", "Player"].concat(),
        ["krill", "-", "player"].concat(),
        ["krill", "_", "player"].concat(),
    ];
    for spelling in &spellings {
        let text = format!("scheme {spelling}-iOS");
        let blocked: Vec<(String, Vec<u8>)> = vec![
            (format!("App/{spelling}.xcodeproj"), b"ok".to_vec()),
            ("a.txt".into(), text.clone().into_bytes()),
            ("a.gz".into(), gzipped(text.as_bytes())),
            ("a.zip".into(), zip(&format!("{spelling}.txt"), b"ok", 0)),
            ("b.zip".into(), zip("a.txt", text.as_bytes(), 8)),
            (
                "a.json".into(),
                format!("\"{}\"", STANDARD.encode(&text)).into_bytes(),
            ),
            (
                "b.json".into(),
                format!("\"{}\"", STANDARD.encode(zip("a.txt", text.as_bytes(), 8))).into_bytes(),
            ),
        ];
        for (path, data) in blocked {
            assert!(
                !check(&path, &data).is_empty(),
                "should block {path} ({spelling})"
            );
        }
    }
    let passing =
        "Krill-iOS krill.kr.toml Krill-Verify-1 krill-plugin Krill plays krillplay krill_play";
    let passed: Vec<(String, Vec<u8>)> = vec![
        ("App/Krill.xcodeproj".into(), passing.as_bytes().to_vec()),
        ("a.gz".into(), gzipped(passing.as_bytes())),
        ("a.zip".into(), zip("Krill.txt", passing.as_bytes(), 8)),
        ("a.json".into(), STANDARD.encode(passing).into_bytes()),
    ];
    for (path, data) in passed {
        assert_eq!(
            check(&path, &data),
            Vec::<String>::new(),
            "should pass {path}"
        );
    }
}
