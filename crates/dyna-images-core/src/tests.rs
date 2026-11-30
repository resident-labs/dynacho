use std::collections::BTreeMap;

use crate::{
    BaseImageRef, BuildLease, CONTAINERFILE, EnsureState, FileEntry, HostBuildRecord, ImageError,
    ImageMeta, MAX_IMAGE_BYTES, MAX_IMAGES_PER_ROOM, MAX_LEASE_TTL_SECS, MAX_ROOM_BYTES,
    base64_decode, base64_encode, build_tar, can_acquire_lease, check_recipe, check_scope_limits,
    compute_ensure_state, def_key, image_tag, is_lease_active, lease_ttl_secs, resolve_base_tag,
    resolve_image_tag, tree_id, validate_files, validate_name, validate_path,
};

fn text_files(pairs: &[(&str, &str)]) -> BTreeMap<String, FileEntry> {
    pairs
        .iter()
        .map(|&(k, v)| (k.to_owned(), FileEntry::text(v, false)))
        .collect()
}

fn meta_with(scope: &str, name: &str, tree: &str, base: Option<BaseImageRef>) -> ImageMeta {
    ImageMeta {
        scope: scope.to_owned(),
        name: name.to_owned(),
        tree_id: tree.to_owned(),
        tag: image_tag(name, "", tree),
        base,
        files: vec![CONTAINERFILE.to_owned()],
        total_bytes: 32,
        updated_at_secs: 1,
    }
}

#[test]
fn tag_depends_on_base_and_tree() {
    let tag = image_tag("toolchain", "dyna-base:one", "tree-a");
    assert_eq!(tag, image_tag("toolchain", "dyna-base:one", "tree-a"));
    assert_ne!(tag, image_tag("toolchain", "dyna-base:two", "tree-a"));
    assert_ne!(tag, image_tag("toolchain", "dyna-base:one", "tree-b"));
    assert!(tag.starts_with("dyna-img-toolchain:"));
}

#[test]
fn tree_id_changes_on_content_path_or_exec_bit() {
    let f1 = text_files(&[(CONTAINERFILE, "ARG DYNA_BASE\nFROM ${DYNA_BASE}\n")]);
    let f2 = text_files(&[(CONTAINERFILE, "ARG DYNA_BASE\nFROM ${DYNA_BASE}\n")]);
    let f3 = text_files(&[
        (CONTAINERFILE, "ARG DYNA_BASE\nFROM ${DYNA_BASE}\n"),
        ("setup.sh", "x"),
    ]);
    let mut f4 = f3.clone();
    f4.insert("setup.sh".to_owned(), FileEntry::text("x", true));
    let id1 = tree_id(&f1).unwrap();
    let id2 = tree_id(&f2).unwrap();
    let id3 = tree_id(&f3).unwrap();
    let id4 = tree_id(&f4).unwrap();
    assert_eq!(id1, id2);
    assert_ne!(id1, id3);
    assert_ne!(id3, id4);
    assert_ne!(
        image_tag("rust", "base", &id1),
        image_tag("rust", "base", &id3)
    );
}

#[test]
fn name_and_path_validation_rejects_traversal_and_bad_names() {
    for valid in ["rust", "ci-runner", "a0", "img_1.2-3"] {
        assert!(validate_name(valid).is_ok(), "{valid}");
    }
    for invalid in [
        "",
        "Rust Box",
        "UPPER",
        "-leading",
        ".hidden",
        "_under",
        "..",
        ".",
        "/etc",
        "a/b",
        "../../room_b/images/secret",
        &"a".repeat(65),
    ] {
        assert!(matches!(
            validate_name(invalid),
            Err(ImageError::InvalidName(_))
        ));
    }
    for bad_path in [
        "",
        "/abs",
        "dir/",
        "../escape",
        "a/../b",
        "a/./b",
        "a//b",
        "a\\b",
        "bad\0name",
    ] {
        assert!(matches!(
            validate_path(bad_path),
            Err(ImageError::InvalidPath(_))
        ));
    }
    assert!(validate_path("Containerfile").is_ok());
    assert!(validate_path("scripts/setup.sh").is_ok());
}

#[test]
fn recipe_rejects_invalid_from_and_wrong_base() {
    let cases = [
        ("second from", "ARG DYNA_BASE\nFROM ${DYNA_BASE}\nFROM ubuntu\n"),
        ("first from", "ARG DYNA_BASE\nFROM ubuntu\nFROM ${DYNA_BASE}\n"),
        ("from before arg", "FROM ubuntu\nARG DYNA_BASE\nFROM ${DYNA_BASE}\n"),
        ("joined line", "ARG DYNA_BASE\nFROM ubuntu\nRUN echo \\\nFROM ${DYNA_BASE}\n"),
        ("lowercase from", "ARG DYNA_BASE\nfrom ubuntu\n"),
        ("stage from stage", "ARG DYNA_BASE\nFROM ${DYNA_BASE} AS a\nFROM a\n"),
        ("no arg", "FROM ${DYNA_BASE}\n"),
        ("platform flag", "ARG DYNA_BASE\nFROM --platform=linux/arm64 ${DYNA_BASE}\n"),
        ("run before from", "RUN true\nARG DYNA_BASE\nFROM ${DYNA_BASE}\n"),
        ("commented base", "ARG DYNA_BASE\n# FROM ${DYNA_BASE}\nFROM ubuntu\n"),
        ("wrong var", "ARG DYNA_CI_BASE\nFROM ${DYNA_CI_BASE}\n"),
    ];
    for (label, recipe) in cases {
        assert!(
            matches!(check_recipe(recipe, "DYNA_BASE"), Err(ImageError::InvalidRecipe(_))),
            "{label}"
        );
    }
}

#[test]
fn recipe_accepts_valid_layered_containerfiles() {
    let cases = [
        ("lowercase and comment", "# note\narg DYNA_BASE\n\nfrom ${DYNA_BASE}\nrun true\n"),
        ("bare variable", "ARG DYNA_BASE\nFROM $DYNA_BASE\n"),
        (
            "stages from base",
            "ARG DYNA_BASE\nFROM ${DYNA_BASE} AS build\nRUN true\nFROM ${DYNA_BASE}\nCOPY --from=build /a /a\n",
        ),
        (
            "continued run",
            "ARG DYNA_BASE\nFROM ${DYNA_BASE}\nRUN apt-get update \\\n  && true\n",
        ),
        ("crlf", "ARG DYNA_BASE\r\nFROM ${DYNA_BASE}\r\nRUN true\r\n"),
    ];
    for (label, recipe) in cases {
        assert!(check_recipe(recipe, "DYNA_BASE").is_ok(), "{label}");
    }
    assert!(check_recipe("ARG DYNA_CI_BASE\nFROM ${DYNA_CI_BASE}\nRUN true\n", "DYNA_CI_BASE").is_ok());
}

#[test]
fn recipe_parser_cannot_be_sidestepped() {
    let head = "ARG DYNA_BASE\nFROM ${DYNA_BASE}\n";
    let bad = [
        format!("{head}FROM ubuntu \\"),
        format!("# syntax=evil/frontend\n{head}"),
        format!("# escape=`\n{head}RUN true \\\nFROM ubuntu\n"),
        format!("#check=skip=all\n{head}"),
        format!("# syntax=a/b\n# escape=`\n{head}"),
    ];
    for recipe in &bad {
        assert!(matches!(
            check_recipe(recipe, "DYNA_BASE"),
            Err(ImageError::InvalidRecipe(_))
        ));
    }
    assert!(check_recipe(&format!("{head}\\\n\n"), "DYNA_BASE").is_ok());
    assert!(check_recipe(&format!("# a note\n{head}# escape=x\nRUN true\n"), "DYNA_BASE").is_ok());
}

#[test]
fn validate_files_checks_containerfile_and_image_size_cap() {
    let no_cf = text_files(&[("setup.sh", "echo hi")]);
    assert_eq!(
        validate_files(&no_cf, None),
        Err(ImageError::MissingContainerfile)
    );
    let mut too_big = text_files(&[(CONTAINERFILE, "FROM alpine\n")]);
    too_big.insert(
        "blob".to_owned(),
        FileEntry::text("x".repeat(MAX_IMAGE_BYTES as usize), false),
    );
    assert!(matches!(
        validate_files(&too_big, None),
        Err(ImageError::ImageTooLarge { .. })
    ));
}

#[test]
fn scope_limits_enforce_count_bytes_and_replacement() {
    let mut defs = BTreeMap::new();
    for i in 0..MAX_IMAGES_PER_ROOM {
        let name = format!("i{i}");
        defs.insert(def_key("room_a", &name), meta_with("room_a", &name, "t", None));
    }
    assert!(matches!(
        check_scope_limits(&defs, "room_a", "one-too-many", 16),
        Err(ImageError::RoomImageLimit { .. })
    ));
    assert!(check_scope_limits(&defs, "room_a", "i0", 64).is_ok());
    assert!(check_scope_limits(&defs, "room_b", "i0", 64).is_ok());
    assert!(matches!(
        check_scope_limits(&defs, "room_a", "i0", MAX_ROOM_BYTES),
        Err(ImageError::RoomByteLimit { .. })
    ));
}

#[test]
fn resolved_base_tag_invalidates_dependent_layers() {
    let mut defs = BTreeMap::new();
    let base_v1 = meta_with("global", "ci-runner", "tree-v1", None);
    defs.insert(def_key("global", "ci-runner"), base_v1.clone());
    let layer = meta_with(
        "room_a",
        "ci-runner",
        "layer-tree",
        Some(BaseImageRef {
            image_ref_or_name: "ci-runner".to_owned(),
            build_arg: "DYNA_CI_BASE".to_owned(),
            scope: Some("global".to_owned()),
        }),
    );
    defs.insert(def_key("room_a", "ci-runner"), layer.clone());
    let tag_v1 = resolve_image_tag(&defs, &layer).unwrap();
    assert_eq!(tag_v1, image_tag("ci-runner", &base_v1.tag, "layer-tree"));

    let base_v2 = meta_with("global", "ci-runner", "tree-v2", None);
    defs.insert(def_key("global", "ci-runner"), base_v2.clone());
    let tag_v2 = resolve_image_tag(&defs, &layer).unwrap();
    assert_ne!(tag_v1, tag_v2);
    assert_eq!(tag_v2, image_tag("ci-runner", &base_v2.tag, "layer-tree"));
}

#[test]
fn resolved_base_tag_detects_cycles_and_passes_external_refs() {
    let mut cyclic = BTreeMap::new();
    cyclic.insert(
        def_key("global", "a"),
        meta_with(
            "global",
            "a",
            "ta",
            Some(BaseImageRef {
                image_ref_or_name: "b".to_owned(),
                build_arg: "BASE".to_owned(),
                scope: None,
            }),
        ),
    );
    cyclic.insert(
        def_key("global", "b"),
        meta_with(
            "global",
            "b",
            "tb",
            Some(BaseImageRef {
                image_ref_or_name: "a".to_owned(),
                build_arg: "BASE".to_owned(),
                scope: None,
            }),
        ),
    );
    let a = cyclic.get(&def_key("global", "a")).unwrap();
    assert!(matches!(
        resolve_image_tag(&cyclic, a),
        Err(ImageError::BaseCycle(_))
    ));
    assert_eq!(
        resolve_base_tag(
            &BTreeMap::new(),
            "room_a",
            Some(&BaseImageRef {
                image_ref_or_name: "ghcr.io/example/base:1".to_owned(),
                build_arg: "BASE".to_owned(),
                scope: None,
            })
        )
        .unwrap(),
        "ghcr.io/example/base:1"
    );
}

#[test]
fn tar_is_deterministic_and_base64_roundtrips() {
    let mut files = BTreeMap::new();
    files.insert("b.txt".to_owned(), FileEntry::text("hello", false));
    files.insert("a.sh".to_owned(), FileEntry::text("#!/bin/sh\n", true));
    let tar1 = build_tar(&files).unwrap();
    let tar2 = build_tar(&files).unwrap();
    assert_eq!(tar1, tar2);
    assert_eq!(tar1.len() % 512, 0);
    assert!(tar1.starts_with(b"a.sh\0"));
    let encoded = base64_encode(&tar1);
    let decoded = base64_decode(&encoded).unwrap();
    assert_eq!(decoded, tar1);
}

#[test]
fn lease_ttl_and_ensure_state_transitions() {
    assert_eq!(lease_ttl_secs(None), 660);
    assert_eq!(lease_ttl_secs(Some(10_000)), 70);
    assert_eq!(lease_ttl_secs(Some(5_000_000)), MAX_LEASE_TTL_SECS);
    let lease = BuildLease {
        host_id: "h1".to_owned(),
        holder_id: "holder-1".to_owned(),
        scope: "global".to_owned(),
        name: "rust".to_owned(),
        tag: "dyna-img-rust:abc".to_owned(),
        acquired_at_secs: 100,
        expires_at_secs: 200,
    };
    assert!(is_lease_active(&lease, 150));
    assert!(!can_acquire_lease(Some(&lease), 150));
    assert!(can_acquire_lease(Some(&lease), 200));
    assert_eq!(
        compute_ensure_state("dyna-img-rust:abc", None, Some(&lease), 150),
        (EnsureState::Building, None)
    );
    let rec = HostBuildRecord {
        host_id: "h1".to_owned(),
        scope: "global".to_owned(),
        name: "rust".to_owned(),
        tag: "dyna-img-rust:abc".to_owned(),
        built_at_secs: 180,
        last_error: None,
    };
    assert_eq!(
        compute_ensure_state("dyna-img-rust:abc", Some(&rec), None, 210),
        (EnsureState::Ready, None)
    );
    let failed = HostBuildRecord {
        last_error: Some("boom".to_owned()),
        ..rec
    };
    assert_eq!(
        compute_ensure_state("dyna-img-rust:abc", Some(&failed), None, 210),
        (EnsureState::Failed, Some("boom".to_owned()))
    );
    assert_eq!(
        compute_ensure_state("dyna-img-rust:new", Some(&failed), None, 210),
        (EnsureState::Missing, None)
    );
}
