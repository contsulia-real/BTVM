use super::*;
use crate::memory::Permissions;
use crate::pkg_meta::SemVer;
use crate::tef::TefSegment;

fn dummy_program(meta: Option<PackageMeta>, rules: Vec<&str>) -> TefProgram {
    let mut prog = TefProgram::new(
        0,
        vec![TefSegment {
            address: 0,
            memory_size: 27,
            perms: Permissions {
                read: true,
                write: false,
                exec: true,
            },
            data: vec![0; 6],
        }],
    );
    prog.meta = meta;
    prog.permissions =
        PermissionManifest::new(rules.into_iter().map(str::to_string).collect()).unwrap();
    prog
}

#[test]
fn parses_canonicalizes_and_matches_all_rule_families() {
    let manifest = PermissionManifest::new(vec![
        "gui:window".into(),
        "gui:fullscreen".into(),
        "net:connect:127.0.0.1:8080".into(),
        "net:connect:api.example.com:8000-8080".into(),
        "net:listen:[::1]:9000".into(),
        "fs:read:./assets/./ui".into(),
        "fs:rw:saves".into(),
    ])
    .unwrap();

    assert!(manifest.has_gui());
    assert!(manifest.allows(PermissionKind::GuiWindow, ""));
    assert!(manifest.allows(PermissionKind::GuiFullscreen, ""));
    assert!(!manifest.allows(PermissionKind::GuiClipboardRead, ""));

    assert!(manifest.allows(PermissionKind::NetConnect, "127.0.0.1:8080"));
    assert!(!manifest.allows(PermissionKind::NetConnect, "127.0.0.1:8081"));
    assert!(manifest.allows(PermissionKind::NetConnect, "api.example.com:8050"));
    assert!(manifest.allows(PermissionKind::NetDns, "api.example.com"));
    assert!(!manifest.allows(PermissionKind::NetDns, "other.example.com"));
    assert!(manifest.allows(PermissionKind::NetListen, "[::1]:9000"));

    assert!(manifest.allows(PermissionKind::FsRead, "assets/ui"));
    assert!(manifest.allows(PermissionKind::FsRead, "assets/ui/font.ttf"));
    assert!(!manifest.allows(PermissionKind::FsRw, "assets/ui/font.ttf"));
    assert!(manifest.allows(PermissionKind::FsRead, "saves/slot1.dat"));
    assert!(manifest.allows(PermissionKind::FsRw, "saves/slot1.dat"));

    let local = PermissionManifest::new(vec!["net:local".into()]).unwrap();
    assert!(local.allows(PermissionKind::NetConnect, "127.0.0.1:1234"));
    assert!(local.allows(PermissionKind::NetListen, "localhost:8080"));
    assert!(local.allows(PermissionKind::NetConnect, "[::1]:8080"));
    assert!(local.allows(PermissionKind::NetDns, "localhost"));
    assert!(!local.allows(PermissionKind::NetConnect, "9.9.9.9:53"));

    assert!(PermissionRule::parse("").is_err());
    assert!(PermissionRule::parse("fs:read:../secret").is_err());
    assert!(PermissionRule::parse("fs:rw:/etc/passwd").is_err());
    assert!(PermissionRule::parse("net:connect:127.0.0.1:9000-8000").is_err());
    assert!(PermissionRule::parse("net:connect:127.0.0.1:70000").is_err());
    assert!(PermissionRule::parse("gui:unknown").is_err());
    assert!(PermissionRule::parse("reason:please").is_err());
}

#[test]
fn objective_prompt_contains_no_reason_and_matches_template() {
    let req = PermissionRequest {
        pkg_name: Some("demo"),
        pkg_version: Some("0.1.0"),
        content_hash_short: Some("a1b2c3d4"),
        content_hash_hex: None,
        kind: PermissionKind::NetConnect,
        target: "127.0.0.1:8080",
    };
    let text = req.format_objective_prompt();
    assert!(text.contains("[btvm] 程序 demo (0.1.0, sha256:a1b2c3d4) 请求权限："));
    assert!(text.contains("  权限：net:connect 127.0.0.1:8080"));
    assert!(text.contains("[1] 一直允许  [2] 使用时允许  [3] 本次允许  [4] 不允许"));
}

#[test]
fn four_level_grant_matrix_and_tamper_invalidation() {
    let mut prog = dummy_program(
        Some(PackageMeta::new(
            "demo",
            SemVer::ZERO_ONE_ZERO,
            ContentHash::ZERO,
        )),
        vec![
            "net:connect:127.0.0.1:8080",
            "fs:rw:saves",
            "gui:window",
            "gui:clipboard:read",
        ],
    );
    prog.meta.as_mut().unwrap().content_hash = prog.compute_content_hash().unwrap();
    let id = ProgramIdentity::from_program(&prog);
    assert!(id.hash_verified);

    let mut store = MemoryPermissionStore::new();
    let mut enforcer = PermissionEnforcer::new(false, true);
    enforcer.set_identity(Some(id.clone()));

    let mut prompts = 0usize;
    // Undeclared -> immediate EACCES, zero prompts
    assert_eq!(
        enforcer.authorize(
            PermissionKind::GuiFullscreen,
            "",
            true,
            Some(&mut store),
            |_| {
                prompts += 1;
                PermissionGrant::Always
            }
        ),
        Err(SysError::Eacces)
    );
    assert_eq!(prompts, 0);

    // Out-of-scope -> immediate EACCES, zero prompts
    assert_eq!(
        enforcer.authorize(
            PermissionKind::NetConnect,
            "9.9.9.9:53",
            true,
            Some(&mut store),
            |_| {
                prompts += 1;
                PermissionGrant::Always
            }
        ),
        Err(SysError::Eacces)
    );
    assert_eq!(prompts, 0);

    // Once -> allowed in current session, not persisted
    assert_eq!(
        enforcer.authorize(
            PermissionKind::NetConnect,
            "127.0.0.1:8080",
            true,
            Some(&mut store),
            |_| {
                prompts += 1;
                PermissionGrant::Once
            }
        ),
        Ok(())
    );
    assert_eq!(prompts, 1);
    assert_eq!(
        enforcer.authorize(
            PermissionKind::NetConnect,
            "127.0.0.1:8080",
            true,
            Some(&mut store),
            |_| {
                prompts += 1;
                PermissionGrant::Deny
            }
        ),
        Ok(())
    );
    assert_eq!(prompts, 1);

    // Always -> persisted
    assert_eq!(
        enforcer.authorize(
            PermissionKind::GuiWindow,
            "",
            true,
            Some(&mut store),
            |_| {
                prompts += 1;
                PermissionGrant::Always
            }
        ),
        Ok(())
    );
    assert_eq!(prompts, 2);

    // WhileInUse -> persisted, respects in_use
    assert_eq!(
        enforcer.authorize(
            PermissionKind::GuiClipboardRead,
            "",
            true,
            Some(&mut store),
            |_| {
                prompts += 1;
                PermissionGrant::WhileInUse
            }
        ),
        Ok(())
    );
    assert_eq!(prompts, 3);
    assert_eq!(
        enforcer.authorize(
            PermissionKind::GuiClipboardRead,
            "",
            false,
            Some(&mut store),
            |_| {
                prompts += 1;
                PermissionGrant::Always
            }
        ),
        Err(SysError::Eacces)
    );
    assert_eq!(prompts, 3); // Silent deny when backgrounded, no prompt!

    // Deny -> EACCES
    assert_eq!(
        enforcer.authorize(
            PermissionKind::FsRw,
            "saves",
            true,
            Some(&mut store),
            |_| {
                prompts += 1;
                PermissionGrant::Deny
            }
        ),
        Err(SysError::Eacces)
    );
    assert_eq!(prompts, 4);

    // Second VM run with same verified binary: Always & WhileInUse work from store; Once prompts again
    let mut enforcer2 = PermissionEnforcer::new(false, true);
    enforcer2.set_identity(Some(id));
    let mut prompts2 = 0usize;
    assert_eq!(
        enforcer2.authorize(
            PermissionKind::GuiWindow,
            "",
            false,
            Some(&mut store),
            |_| {
                prompts2 += 1;
                PermissionGrant::Deny
            }
        ),
        Ok(())
    );
    assert_eq!(
        enforcer2.authorize(
            PermissionKind::GuiClipboardRead,
            "",
            false,
            Some(&mut store),
            |_| {
                prompts2 += 1;
                PermissionGrant::Deny
            }
        ),
        Err(SysError::Eacces)
    );
    assert_eq!(
        enforcer2.authorize(
            PermissionKind::GuiClipboardRead,
            "",
            true,
            Some(&mut store),
            |_| {
                prompts2 += 1;
                PermissionGrant::Deny
            }
        ),
        Ok(())
    );
    assert_eq!(prompts2, 0);
    assert_eq!(
        enforcer2.authorize(
            PermissionKind::NetConnect,
            "127.0.0.1:8080",
            true,
            Some(&mut store),
            |_| {
                prompts2 += 1;
                PermissionGrant::Deny
            }
        ),
        Err(SysError::Eacces)
    );
    assert_eq!(prompts2, 1);

    // Tampered binary (stale hash after modifying segment/perms) invalidates hash_verified and ignores store
    let mut tampered = prog.clone();
    tampered.segments[0].data[0] = 1;
    let tampered_id = ProgramIdentity::from_program(&tampered);
    assert!(!tampered_id.hash_verified);
    let mut enforcer3 = PermissionEnforcer::new(false, true);
    enforcer3.set_identity(Some(tampered_id));
    let mut prompts3 = 0usize;
    assert_eq!(
        enforcer3.authorize(
            PermissionKind::GuiWindow,
            "",
            true,
            Some(&mut store),
            |_| {
                prompts3 += 1;
                PermissionGrant::Once
            }
        ),
        Ok(())
    );
    assert_eq!(prompts3, 1);
}

#[test]
fn nonblocking_with_request_and_apply_decision_persist_grants() {
    let mut prog = dummy_program(
        Some(PackageMeta::new(
            "gui_demo",
            SemVer::ZERO_ONE_ZERO,
            ContentHash::ZERO,
        )),
        vec!["gui:window"],
    );
    prog.meta.as_mut().unwrap().content_hash = prog.compute_content_hash().unwrap();
    let id = ProgramIdentity::from_program(&prog);

    let mut store = MemoryPermissionStore::new();
    let mut enforcer = PermissionEnforcer::new(false, true);
    enforcer.set_identity(Some(id.clone()));
    assert_eq!(
        enforcer.needs_interactive_prompt(PermissionKind::GuiWindow, "", Some(&store)),
        Ok(true)
    );
    let scope = enforcer
        .with_request(PermissionKind::GuiWindow, "", |req| req.display_scope())
        .unwrap();
    assert_eq!(scope, "gui:window");

    enforcer
        .apply_decision(
            PermissionKind::GuiWindow,
            "",
            PermissionGrant::WhileInUse,
            true,
            Some(&mut store),
        )
        .unwrap();
    assert_eq!(
        enforcer.needs_interactive_prompt(PermissionKind::GuiWindow, "", Some(&store)),
        Ok(false)
    );

    let mut fresh = PermissionEnforcer::new(false, true);
    fresh.set_identity(Some(id));
    assert_eq!(
        fresh.needs_interactive_prompt(PermissionKind::GuiWindow, "", Some(&store)),
        Ok(false)
    );
    assert_eq!(store.list().unwrap().len(), 1);
}
