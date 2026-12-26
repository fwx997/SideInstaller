//! Local summary only. Do not open account, pairing or registration files.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

#[derive(serde::Deserialize)]
struct Index {
    servers: BTreeMap<String, String>,
}

fn counts(reader: impl Read) -> io::Result<(usize, usize)> {
    let index: Index = serde_json::from_reader(reader.take(1024 * 1024))?;
    let mut records = BTreeSet::new();
    for key in index.servers.values() {
        if key.trim().is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        records.insert(key);
    }
    Ok((index.servers.len(), records.len()))
}

pub fn print_summary(home: &Path) -> ExitCode {
    let path = home.join("isideload/anisette_slots.json");
    let result = std::fs::File::open(path).and_then(counts);
    match result {
        Ok((servers, records)) => println!("已记录线路 {servers}，关联注册记录 {records}"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => println!("本地无线路索引"),
        Err(_) => {
            eprintln!("无法读取本地线路索引");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_summary_uses_only_explicit_mappings() {
        let index = br#"{"servers":{"a":"one","b":"one","c":"two"},"used":{"old":1}}"#;
        assert_eq!(counts(&index[..]).unwrap(), (3, 2));
        assert_eq!(counts(&br#"{"servers":{}}"#[..]).unwrap(), (0, 0));
        for invalid in ["{}", "invalid", r#"{"servers":{"a":""}}"#] {
            assert!(counts(invalid.as_bytes()).is_err());
        }
    }
}