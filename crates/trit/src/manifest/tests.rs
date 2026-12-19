use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use tril::module::FsModuleSource;
use tril::{PackageGraph, PackageId, PackageSpec};

use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("trit-man-{tag}-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn manifest_resolves_workspace_target_diamond_deps_tlibs_and_rejects_cycles() {
    let tmp = TempDir::new("ws");
    let ws = &tmp.0;
    let core_dir = ws.join("core");
    let a_dir = ws.join("lib_a");
    let b_dir = ws.join("lib_b");
    let app_dir = ws.join("app");
    for d in [&core_dir, &a_dir, &b_dir, &app_dir] {
        fs::create_dir_all(d.join("src")).unwrap();
    }
    fs::write(
        ws.join("trit.toml"),
        "[workspace]\nmembers = [\"core\", \"lib_a\", \"lib_b\", \"app\"]\n",
    )
    .unwrap();
    fs::write(
        core_dir.join("trit.toml"),
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\nkind = \"lib\"\n",
    )
    .unwrap();
    fs::write(
        core_dir.join("src").join("lib.tril"),
        "pub val K: i27 = 7\n",
    )
    .unwrap();

    for (dir, name) in [(&a_dir, "lib_a"), (&b_dir, "lib_b")] {
        fs::write(
            dir.join("trit.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[dependencies]\ncore = {{ path = \"../core\" }}\n"),
        )
        .unwrap();
        fs::write(
            dir.join("src").join("lib.tril"),
            "use core.K\npub func f() -> i27 { return K }\n",
        )
        .unwrap();
    }
    fs::write(
        app_dir.join("trit.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nkind = [\"bin\"]\n[dependencies]\nlib_a = { path = \"../lib_a\" }\nlib_b = { path = \"../lib_b\" }\n",
    )
    .unwrap();
    fs::write(
        app_dir.join("src").join("main.tril"),
        "func main() -> i27 { return 0 }\n",
    )
    .unwrap();

    let ctx = load_project_context(&app_dir.join("trit.toml")).unwrap();
    assert_eq!(
        fs::canonicalize(&ctx.target_dir).unwrap_or_else(|_| ctx.target_dir.clone()),
        fs::canonicalize(ws).unwrap().join("target")
    );
    let graph =
        build_package_graph_for_entry(&ctx.packages[0], app_dir.join("src"), false, false).unwrap();
    assert_eq!(graph.packages.len(), 4);
    assert_eq!(
        graph.packages[1].deps["core"],
        graph.packages[3].deps["core"]
    );

    // Phase 2A `{ tlib = "..." }` resolves real precompiled `.tlib` and deduplicates diamond deps.
    let pre_tlib = ws.join("pre.tlib");
    let core_graph =
        build_package_graph_for_entry(&ctx.packages[0], core_dir.join("src"), false, false)
            .unwrap();
    let _ = core_graph;
    let tlib_bytes = tril::compile_file_to_tlib_bytes_with_packages(
        &core_dir.join("src").join("lib.tril"),
        "pre",
        &PackageGraph {
            root: PackageId(0),
            std_tlib: None,
            packages: vec![PackageSpec {
                id: PackageId(0),
                name: "pre".into(),
                source: Box::new(FsModuleSource {
                    root_dir: core_dir.join("src"),
                }),
                deps: HashMap::new(),
                tlib_archive: None,
            }],
        },
    )
    .unwrap();
    fs::write(&pre_tlib, tlib_bytes).unwrap();
    fs::write(
        a_dir.join("trit.toml"),
        "[package]\nname = \"lib_a\"\nversion = \"0.1.0\"\n[dependencies]\npre = { tlib = \"../pre.tlib\" }\n",
    )
    .unwrap();
    fs::write(
        app_dir.join("trit.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\nlib_a = { path = \"../lib_a\" }\npre = { tlib = \"../pre.tlib\" }\n",
    )
    .unwrap();
    let ctx_tlib = load_project_context(&app_dir.join("trit.toml")).unwrap();
    let tlib_graph =
        build_package_graph_for_entry(&ctx_tlib.packages[0], app_dir.join("src"), false, false)
            .unwrap();
    // app (0), lib_a (1), pre.tlib (2) -> diamond `.tlib` deduplicated to a single PackageId!
    assert_eq!(tlib_graph.packages.len(), 3);
    assert_eq!(
        tlib_graph.packages[0].deps["pre"],
        tlib_graph.packages[1].deps["pre"]
    );
    assert!(tlib_graph.packages[2].tlib_archive.is_some());

    // Phase 2B `{ dyna = "..." }` validates real `.dyna` image & mounts cleanly (and rejects invalid files).
    fs::write(
        core_dir.join("src").join("lib.tril"),
        "pub func add1(x: i27) -> i27 { return x + 1 }\n",
    )
    .unwrap();
    let pre_dyna = ws.join("pre.dyna");
    let dyna_bytes = tril::compile_file_to_dyna_bytes_with_packages(
        &core_dir.join("src").join("lib.tril"),
        "pre_dyna",
        &PackageGraph {
            root: PackageId(0),
            std_tlib: None,
            packages: vec![PackageSpec {
                id: PackageId(0),
                name: "pre_dyna".into(),
                source: Box::new(FsModuleSource {
                    root_dir: core_dir.join("src"),
                }),
                deps: HashMap::new(),
                tlib_archive: None,
            }],
        },
    )
    .unwrap();
    fs::write(&pre_dyna, dyna_bytes).unwrap();
    fs::write(
        app_dir.join("trit.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\npre = { dyna = \"../pre.dyna\" }\n",
    )
    .unwrap();
    let ctx_dyna = load_project_context(&app_dir.join("trit.toml")).unwrap();
    let dyna_graph =
        build_package_graph_for_entry(&ctx_dyna.packages[0], app_dir.join("src"), false, false)
            .unwrap();
    assert_eq!(dyna_graph.packages.len(), 2);
    let dep_ref = dyna_graph.packages[1].source.dyna_dep_ref().unwrap();
    assert_eq!(dep_ref.name, "pre_dyna");
    assert_eq!(dep_ref.version_req, "^0.1.0");
    assert!(!dep_ref.preferred_hash.is_zero());
    let mounted = collect_declared_dyna_dirs(&ctx_dyna.packages[0], false);
    assert_eq!(mounted.len(), 1);

    // Invalid/missing `.dyna` file produces clear diagnostic.
    fs::write(
        app_dir.join("trit.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\npre = { dyna = \"../missing.dyna\" }\n",
    )
    .unwrap();
    let ctx_bad_dyna = load_project_context(&app_dir.join("trit.toml")).unwrap();
    let dyna_err =
        build_package_graph_for_entry(&ctx_bad_dyna.packages[0], app_dir.join("src"), false, false)
            .err()
            .unwrap();
    assert!(dyna_err.contains("dyna dependency 'pre'"), "{dyna_err}");

    // Cycle detection across packages.
    fs::write(
        a_dir.join("trit.toml"),
        "[package]\nname = \"lib_a\"\nversion = \"0.1.0\"\n[dependencies]\nlib_b = { path = \"../lib_b\" }\n",
    )
    .unwrap();
    fs::write(
        b_dir.join("trit.toml"),
        "[package]\nname = \"lib_b\"\nversion = \"0.1.0\"\n[dependencies]\nlib_a = { path = \"../lib_a\" }\n",
    )
    .unwrap();
    fs::write(
        app_dir.join("trit.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\nlib_a = { path = \"../lib_a\" }\n",
    )
    .unwrap();
    let ctx_cyc = load_project_context(&app_dir.join("trit.toml")).unwrap();
    let cyc_err =
        build_package_graph_for_entry(&ctx_cyc.packages[0], app_dir.join("src"), false, false)
            .err()
            .unwrap();
    assert!(cyc_err.contains("circular package dependency"), "{cyc_err}");
}

#[test]
fn permissions_manifest_builds_into_tef_and_rejects_reason_fields() {
    let tmp = TempDir::new("perms");
    let root = &tmp.0;
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src").join("main.tril"),
        "func main() -> i27 { return 0 }\n",
    )
    .unwrap();

    // Unknown justification field like `reason` or `description` MUST be rejected.
    fs::write(
        root.join("trit.toml"),
        "[package]\nname = \"perm_app\"\nversion = \"0.1.0\"\n[permissions]\nnet = \"local\"\nreason = \"need network\"\n",
    )
    .unwrap();
    let err = load_project_context(&root.join("trit.toml")).err().unwrap();
    assert!(err.contains("unknown field"), "{err}");

    // Rejected [permissions] with removed `gui` field.
    fs::write(
        root.join("trit.toml"),
        "[package]\nname = \"perm_app\"\nversion = \"0.1.0\"\n[permissions]\ngui = [\"window\"]\n",
    )
    .unwrap();
    let err = load_project_context(&root.join("trit.toml")).err().unwrap();
    assert!(err.contains("unknown field"), "{err}");

    // Valid [permissions] with net and fs builds into TEF v2 with verified hash.
    fs::write(
        root.join("trit.toml"),
        "[package]\nname = \"perm_app\"\nversion = \"0.1.0\"\n[permissions]\nnet = [\"connect:127.0.0.1:8080\"]\nfs = [\"read:assets\"]\n",
    )
    .unwrap();
    let ctx = load_project_context(&root.join("trit.toml")).unwrap();
    let mut out = Vec::new();
    let artifact = crate::pipeline::build_context(
        &ctx,
        &crate::pipeline::TargetSelector::Bin,
        crate::pipeline::EmitMode::Tef,
        &mut out,
    )
    .unwrap()
    .unwrap();
    let bytes = fs::read(&artifact.tef_path).unwrap();
    let prog = tril::tef::TefProgram::from_bytes(&bytes).unwrap();
    assert_eq!(prog.format_version(), 2);
    assert_eq!(
        prog.permissions.rules(),
        &[
            "fs:read:assets".to_string(),
            "net:connect:127.0.0.1:8080".to_string(),
        ]
    );
    let meta = prog.meta.as_ref().unwrap();
    assert_eq!(prog.compute_content_hash().unwrap(), meta.content_hash);
}
