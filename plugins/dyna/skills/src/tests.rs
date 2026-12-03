use super::pack::{Save, check_name, check_path, header};
use std::collections::BTreeMap;

#[test]
fn names_and_paths_identify_only_files_within_one_pack() {
    for name in [
        "",
        "abcdef!",
        "-starts",
        "ends-",
        "double--hyphen",
        "../x",
        "A",
        &"a".repeat(65),
    ] {
        assert!(check_name(name).is_err(), "{name:?}");
    }
    assert!(check_name("release-notes-2").is_ok());
    for path in [
        "",
        "/tmp/x",
        "a//b",
        "a/",
        "a/../secret",
        "./a",
        "a\\b",
        "D:/a",
        "name\nline",
        &"a".repeat(161),
    ] {
        assert!(check_path(path).is_err(), "{path:?}");
    }
    assert!(check_path("examples/sample_1.txt").is_ok());
}

#[test]
fn frontmatter_cannot_introduce_extra_prompt_lines_or_a_different_audience() {
    let start = "---\nname: edit\n";
    for fields in [
        "description: Valid\ndescription: Other",
        "description: Valid\nmore",
        "description: </dyna_skills>",
        "description: Valid\ndyna-audience: roots",
        "description: Valid\ndyna-audience: all\ndyna-audience: root",
        "description: \"line\\nnext\"",
        "description: \"line\\u2029next\"",
        "description:  ",
        "description: Valid\nname: other",
        "description: \"left\\u2028right\"",
        "description: header\rmore",
        &format!("description: {}", "a".repeat(300)),
    ] {
        assert!(
            header("edit", &format!("{start}{fields}\n---\nBody")).is_err(),
            "{fields:?}"
        );
    }
    for doc in [
        "description: Missing frontmatter",
        "---\nname: other\ndescription: OK\n---\nBody",
        "---\nname: edit\n---\nBody",
        "---\nname: edit\ndescription: OK",
        "---\nname: edit\ndescription: OK\n---\n",
    ] {
        assert!(header("edit", doc).is_err(), "{doc:?}");
    }
    let root = header(
        "edit",
        "---\r\nname: edit\r\ndescription: Use when editing.\r\ndyna-audience: root\r\n---\r\nBody",
    )
    .unwrap();
    assert!(root.root_only);
    assert_eq!(root.description, "Use when editing.");
}

#[test]
fn yaml_descriptions_are_decoded_and_extra_metadata_is_not_published() {
    let quoted = "---\nname: 'edit'\ndescription: \"Après l’été: 日本語.\"\ndyna-audience: 'root'\nmetadata:\n  author: Hidden\n---\nBody";
    let summary = header("edit", quoted).unwrap();
    assert!(summary.root_only);
    assert_eq!(summary.description, "Après l’été: 日本語.");
    assert!(!serde_json::to_string(&summary).unwrap().contains("Hidden"));
    let folded = "---\nname: edit\ndescription: >-\n  Review changes,\n  then publish.\n---\nBody";
    assert_eq!(
        header("edit", folded).unwrap().description,
        "Review changes, then publish."
    );
    let non_ascii = format!(
        "---\nname: edit\ndescription: {}\n---\nBody",
        "本".repeat(299)
    );
    assert!(header("edit", &non_ascii).is_ok());
}

#[test]
fn pack_caps_cover_every_file_and_their_combined_size() {
    let pack = |companions| Save {
        name: "edit".into(),
        skill_md: "---\nname: edit\ndescription: Edit files\n---\nBody".into(),
        companions,
    };
    for files in [
        BTreeMap::from([("bad".into(), "x\0y".into())]),
        BTreeMap::from([("bad".into(), "x".repeat(65537))]),
        BTreeMap::from([
            ("x".into(), "x".repeat(65536)),
            ("y".into(), "y".repeat(65536)),
        ]),
        (0..17).map(|i| (i.to_string(), String::new())).collect(),
        BTreeMap::from([("SKILL.md".into(), "x".into())]),
    ] {
        assert!(pack(files).validate().is_err());
    }
    assert!(
        pack(BTreeMap::from([(
            "examples/README.md".into(),
            "x".repeat(65536)
        )]))
        .validate()
        .is_ok()
    );
}
