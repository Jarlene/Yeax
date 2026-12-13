//! Read only workflow scripts from a Yeah-compatible bundle. Never unpack
//! archive paths onto the filesystem or execute installation hooks.
use std::collections::BTreeMap;
use std::io::Read;

use anyhow::Result;
use anyhow::ensure;
use flate2::read::GzDecoder;

const MAX_BYTES: u64 = 50 * 1024 * 1024;

pub fn scripts(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    let mut archive = tar::Archive::new(GzDecoder::new(bytes).take(MAX_BYTES));
    let mut scripts = BTreeMap::new();
    let mut version = None;
    for (i, entry) in archive.entries()?.enumerate() {
        ensure!(i < 1000, "too many bundle entries");
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        ensure!(entry.size() <= 1024 * 1024, "oversized bundle entry");
        let path = entry.path()?.into_owned();
        let path = path.strip_prefix(".").unwrap_or(&path);
        if path == std::path::Path::new("bundle.json") {
            let metadata: serde_json::Value = serde_json::from_reader(entry)?;
            version = metadata["version"].as_str().map(str::to_owned);
        } else if let Ok(relative) = path.strip_prefix("workflows")
            && relative.extension().is_some_and(|ext| ext == "rhai")
        {
            let name = relative
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("invalid workflow filename"))?;
            ensure!(
                !name.contains(['/', '\\']) && relative.file_name().is_some(),
                "invalid workflow filename"
            );
            let mut script = String::new();
            entry.read_to_string(&mut script)?;
            ensure!(
                scripts.insert(name.to_owned(), script).is_none(),
                "duplicate workflow filename"
            );
        }
    }
    ensure!(archive.into_inner().limit() > 0, "oversized bundle");
    ensure!(
        version.is_some_and(|s| !s.trim().is_empty()),
        "missing bundle version"
    );
    Ok(scripts)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn archive(names: &[&str]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(encoder);
        for name in names {
            let mut header = tar::Header::new_gnu();
            let body = if *name == "bundle.json" {
                r#"{"version":"v1"}"#
            } else {
                "hello"
            };
            header.set_size(body.len() as u64);
            header.set_cksum();
            builder
                .append_data(&mut header, name, body.as_bytes())
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }
    #[test]
    fn workflow_archive_is_bounded_to_the_workflow_directory() {
        let items = scripts(&archive(&[
            "bundle.json",
            "skills/foo.md",
            "workflows/sample.rhai",
        ]))
        .unwrap();
        assert_eq!(
            items,
            BTreeMap::from([("sample.rhai".into(), "hello".into())])
        );
        assert!(scripts(&archive(&["workflows/sample.rhai"])).is_err());
        assert!(scripts(&archive(&["bundle.json", "workflows/a/b.rhai"])).is_err());
        assert!(
            scripts(&archive(&[
                "bundle.json",
                "workflows/a.rhai",
                "workflows/a.rhai"
            ]))
            .is_err()
        );
    }
}
