//! Which instruments play a given document, so an edit to a voice or patch that more than one of them
//! shares can say so before it is made.

use std::path::Path;

use reuben_api::engine::wire::Library;

/// The names of the instruments of `library` whose tree reads the document the server names
/// `source`, sorted. An entry that is `source` itself is the document, not a user of it.
///
/// An instrument is named by its `instrument` name, or by its file's stem when it has none.
pub fn users(library: &Library, source: &str) -> Vec<String> {
    let mut names: Vec<String> = (library.instruments.iter())
        .filter(|entry| entry.name != source && entry.reads.iter().any(|read| read == source))
        .map(|entry| {
            entry.title.clone().unwrap_or_else(|| {
                let stem = Path::new(&entry.name).file_stem().unwrap_or_default();
                stem.to_string_lossy().into_owned()
            })
        })
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use reuben_api::engine::wire::LibraryEntry;
    use reuben_native::test_support::within;
    use serde_json::json;

    use super::*;
    use crate::session::test_support::{Rig, Scratch};

    const HANG_SECS: u64 = 60;

    /// Who the server's library says uses `relative`, a file of the rig's library.
    fn served_users(rig: &Rig, relative: &str) -> Vec<String> {
        let library = rig
            .channel()
            .library()
            .expect("the server lists its library");
        let source = (rig.session.tree().documents().iter())
            .map(|d| d.source.clone())
            .find(|source| crate::session::test_support::names(source, &rig.lib.join(relative)))
            .unwrap_or_else(|| panic!("{relative} is in the tree"));
        users(&library, &source)
    }

    /// A library of the test's own, so that a new library instrument changes nothing here. `duo`
    /// plays `voices/lead.json` twice and `trio` once; the lead nests `patches/tail.json`; `trio`
    /// alone plays `voices/pluck.json`; `drone` plays none of them. Returns `trio`'s file.
    fn shared_voice_library(scratch: &Scratch) -> PathBuf {
        let write = |relative: &str, doc: serde_json::Value| {
            let path = scratch.path("lib").join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).expect("create the directory");
            std::fs::write(&path, doc.to_string()).expect("write a document");
            path
        };
        let osc = json!({"type": "oscillator", "address": "/osc"});
        let gate = json!({"type": "f32", "default": 0.0, "min": 0.0, "max": 1.0});
        let sounds = |name: &str| {
            json!({
                "format_version": 3, "instrument": name,
                "interface": {
                    "inputs": {"gate": gate},
                    "outputs": {"audio": {"from": "/osc.audio"}}
                },
                "nodes": [osc]
            })
        };
        write("patches/tail.json", sounds("tail"));
        write("voices/pluck.json", sounds("pluck"));
        write("drone.json", sounds("drone"));
        write(
            "voices/lead.json",
            json!({
                "format_version": 3, "instrument": "lead",
                "resources": {"tail": "../patches/tail.json"},
                "interface": {
                    "inputs": {"gate": gate},
                    "outputs": {"audio": {"from": "/tail.audio"}}
                },
                "nodes": [{"type": "subpatch", "address": "/tail", "patch": "tail"}]
            }),
        );
        let plays = |name: &str, first: &str, second: &str| {
            json!({
                "format_version": 3, "instrument": name,
                "resources": {"first": first, "second": second},
                "interface": {"outputs": {"out": {"from": "/mix.out"}}},
                "nodes": [
                    {"type": "voicer", "address": "/a", "voice": "first", "config": {"voices": 1}},
                    {"type": "voicer", "address": "/b", "voice": "second", "config": {"voices": 1}},
                    {"type": "add_f32_signal", "address": "/mix",
                     "inputs": {"a": {"from": "/a"}, "b": {"from": "/b"}}}
                ]
            })
        };
        write(
            "duo.json",
            plays("duo", "voices/lead.json", "voices/lead.json"),
        );
        write(
            "trio.json",
            plays("trio", "voices/lead.json", "voices/pluck.json"),
        )
    }

    #[test]
    fn users_are_the_library_instruments_whose_tree_reads_it() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("users_shared");
            let top = shared_voice_library(&scratch);
            let rig = Rig::on(scratch, top);
            assert_eq!(served_users(&rig, "voices/lead.json"), ["duo", "trio"]);
            // Reached only through the lead, and counted once however many voices reach it.
            assert_eq!(served_users(&rig, "patches/tail.json"), ["duo", "trio"]);
            assert_eq!(served_users(&rig, "voices/pluck.json"), ["trio"]);
        });
    }

    #[test]
    fn the_document_itself_and_an_entry_that_does_not_read_are_no_users() {
        let entry = |name: &str, title: Option<&str>, reads: &[&str]| LibraryEntry {
            name: name.to_string(),
            title: title.map(str::to_string),
            description: None,
            error: None,
            reads: reads.iter().map(|r| r.to_string()).collect(),
            origin: Default::default(),
        };
        let library = Library {
            instruments: vec![
                entry("/l/voice.json", Some("voice"), &["/l/voice.json"]),
                entry("/l/b.json", Some("b"), &["/l/b.json", "/l/voice.json"]),
                entry("/l/a.json", None, &["/l/a.json", "/l/voice.json"]),
                entry("/l/broken.json", None, &[]),
            ],
            dirs: Vec::new(),
        };
        assert_eq!(users(&library, "/l/voice.json"), ["a", "b"]);
        assert!(users(&library, "/l/elsewhere.json").is_empty());
    }
}
