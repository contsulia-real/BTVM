use std::time::{Duration, Instant};

use winit::keyboard::{Key, NamedKey};

use crate::font::FontCache;
use crate::renderer::{GlobalsUniform, ShapeInstance, TexInstance};
use crate::trusted_dialog::{ARMING_DELAY, TRUSTED_WINDOW_TITLE, TrustedDialogState};
use crate::{DrawCmd, TrustedPromptDecision, TrustedPromptRequest};

#[test]
fn font_cache_measures_and_rasterizes_text() {
    let mut cache = FontCache::new();
    let empty = cache.measure_text("", 16, 0);
    assert_eq!(empty.width_px, 0);
    assert!(empty.height_px >= 16);

    let hello = cache.measure_text("Hello BTVM!", 18, 0);
    assert!(hello.width_px > 0);
    assert!(hello.height_px >= 18);

    let raster = cache.rasterize_text("ABC", 16, 0xFF00_00FF, 0);
    assert!(raster.width > 0);
    assert!(raster.height > 0);
    assert_eq!(
        raster.rgba8.len(),
        (raster.width as usize) * (raster.height as usize) * 4
    );
}

#[test]
fn trusted_dialog_enforces_400ms_arming_and_objective_content() {
    let t0 = Instant::now();
    let req = TrustedPromptRequest {
        pkg_name: Some("demo_game".into()),
        pkg_version: Some("0.1.0".into()),
        content_hash_short: Some("0123456789abcdef".into()),
        display_scope: "gui:clipboard:read".to_string(),
    };
    let mut state = TrustedDialogState::new(req, t0);

    // Default focus is Deny (index 3) and title is host-fixed.
    assert_eq!(state.focused_index(), 3);
    assert_eq!(TRUSTED_WINDOW_TITLE, "[BTVM Security] 权限确认");

    // Before 400ms: Allow keys & clicks are ignored; Deny / Esc / Enter-on-Deny work immediately!
    let t_early = t0 + Duration::from_millis(100);
    assert!(!state.is_armed(t_early));
    assert_eq!(state.handle_click(40.0, 210.0, t_early), None); // Always button ignored
    assert_eq!(state.handle_key(&Key::Character("1".into()), t_early), None);
    assert_eq!(state.handle_key(&Key::Character("3".into()), t_early), None);
    assert_eq!(
        state.handle_click(410.0, 210.0, t_early),
        Some(TrustedPromptDecision::Deny)
    );
    assert_eq!(
        state.handle_key(&Key::Named(NamedKey::Escape), t_early),
        Some(TrustedPromptDecision::Deny)
    );
    assert_eq!(
        state.handle_key(&Key::Named(NamedKey::Enter), t_early),
        Some(TrustedPromptDecision::Deny)
    );

    // After 400ms: Allow buttons become active.
    let t_armed = t0 + ARMING_DELAY;
    assert!(state.is_armed(t_armed));
    assert_eq!(
        state.handle_click(40.0, 210.0, t_armed),
        Some(TrustedPromptDecision::Always)
    );
    assert_eq!(
        state.handle_key(&Key::Character("2".into()), t_armed),
        Some(TrustedPromptDecision::WhileInUse)
    );
    assert_eq!(
        state.handle_key(&Key::Character("3".into()), t_armed),
        Some(TrustedPromptDecision::Once)
    );

    // Objective draw commands contain verified identity + scope, never developer/guest prose.
    let cmds = state.build_draw_commands(t_armed);
    let text_blobs: Vec<&str> = cmds
        .iter()
        .filter_map(|c| match c {
            DrawCmd::DrawText { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(text_blobs.iter().any(|t| t.contains("demo_game (0.1.0)")));
    assert!(text_blobs.iter().any(|t| t.contains("0123456789abcdef")));
    assert!(text_blobs.iter().any(|t| t.contains("gui:clipboard:read")));
}

#[test]
fn shader_pod_structs_have_expected_alignments() {
    assert_eq!(size_of::<GlobalsUniform>(), 16);
    assert_eq!(size_of::<ShapeInstance>(), 64);
    assert_eq!(size_of::<TexInstance>(), 48);
}
