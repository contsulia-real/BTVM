use std::time::{Duration, Instant};

use winit::keyboard::{Key, NamedKey};
use winit::window::ResizeDirection as WinitResizeDir;

use crate::font::FontCache;
use crate::renderer::{GlobalsUniform, ShapeInstance, TexInstance};
use crate::trusted_dialog::{
    ARMING_DELAY, AppBarButton, AppBarHit, DIALOG_HEIGHT, FocusTarget, TRUSTED_WINDOW_TITLE,
    TrustedDialogState, format_permission_label, hit_test_appbar, hit_test_resize_border,
};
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
fn trusted_dialog_uses_two_buttons_human_labels_and_400ms_arming() {
    let t0 = Instant::now();
    let req = TrustedPromptRequest {
        pkg_name: Some("demo_game".into()),
        pkg_version: Some("0.1.0".into()),
        content_hash_short: Some("0123456789abcdef".into()),
        display_scope: "gui:clipboard:read".to_string(),
    };
    let mut state = TrustedDialogState::new(req, t0);

    assert_eq!(state.focused_target(), FocusTarget::Deny);
    assert_eq!(TRUSTED_WINDOW_TITLE, "[BTVM Security] 权限确认");
    assert_eq!(format_permission_label("gui:window"), "创建并显示应用窗口");
    assert_eq!(
        format_permission_label("net:connect 127.0.0.1:8080"),
        "访问网络：127.0.0.1:8080"
    );

    let cmds = state.build_draw_commands(t0);
    let texts: Vec<&str> = cmds
        .iter()
        .filter_map(|c| match c {
            DrawCmd::DrawText { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(texts.iter().any(|t| t.contains("demo_game")));
    assert!(texts.contains(&"读取剪贴板内容"));
    assert!(texts.contains(&"使用时允许"));
    assert!(texts.contains(&"不允许"));
    assert!(!texts.iter().any(|t| t.contains("更多选择")));
    assert!(!texts.iter().any(|t| t.contains("一直允许")));
    assert!(!texts.iter().any(|t| t.contains("本次允许")));
    assert!(!texts.iter().any(|t| t.contains("0123456789abcdef")));
    assert!(!texts.iter().any(|t| t.contains("gui:clipboard:read")));

    // Before 400ms: WhileInUse ignored; Deny / Esc / Enter-on-Deny work immediately.
    let t_early = t0 + Duration::from_millis(100);
    assert!(!state.is_armed(t_early));
    assert_eq!(state.handle_click(60.0, 130.0, t_early), None);
    assert_eq!(
        state.handle_click(250.0, 130.0, t_early),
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

    // After 400ms: WhileInUse activates; Tab toggles focus cleanly.
    let t_armed = t0 + ARMING_DELAY;
    assert!(state.is_armed(t_armed));
    assert_eq!(
        state.handle_click(60.0, 130.0, t_armed),
        Some(TrustedPromptDecision::WhileInUse)
    );
    assert_eq!(state.handle_key(&Key::Named(NamedKey::Tab), t_armed), None);
    assert_eq!(state.focused_target(), FocusTarget::WhileInUse);
    assert_eq!(
        state.handle_key(&Key::Named(NamedKey::Enter), t_armed),
        Some(TrustedPromptDecision::WhileInUse)
    );
}

#[test]
fn shader_pod_structs_have_expected_alignments() {
    assert_eq!(size_of::<GlobalsUniform>(), 16);
    assert_eq!(size_of::<ShapeInstance>(), 96);
    assert_eq!(size_of::<TexInstance>(), 64);
}

#[test]
fn trusted_overlay_mounts_below_guest_appbar_and_hit_tests_appbar_and_resize() {
    let t0 = Instant::now();
    let req = TrustedPromptRequest {
        pkg_name: Some("gallery".into()),
        pkg_version: Some("0.1.0".into()),
        content_hash_short: Some("abcdef0123456789".into()),
        display_scope: "gui:window".to_string(),
    };
    let state = TrustedDialogState::new(req, t0);
    let t_armed = t0 + ARMING_DELAY;
    // Surface 1000x700 => card 360x172 centered below 40px guest AppBar: ox = 320, oy = 40 + (660 - 172)/2 = 284
    let cmds = state.build_overlay_commands(1000, 700, false, t_armed, None);
    assert_eq!(i64::from(DIALOG_HEIGHT), 172);
    assert!(matches!(
        cmds[0],
        DrawCmd::FillRect {
            x: 0,
            y: 40,
            w: 1000,
            h: 660,
            ..
        }
    ));
    assert!(cmds.iter().any(|c| matches!(
        c,
        DrawCmd::FillRect {
            x: 320,
            y: 284,
            radius: 24,
            ..
        }
    )));
    // Must not draw any fake host AppBar text inside overlay commands.
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, DrawCmd::DrawText { y, .. } if *y < 40))
    );
    // Deny at local (186..340, 112..152) -> global (506..660, 396..436)
    assert_eq!(
        state.handle_click_in_surface(560.0, 415.0, 1000.0, 700.0, t_armed),
        Some(TrustedPromptDecision::Deny)
    );
    // WhileInUse at local (20..174, 112..152) -> global (340..494, 396..436)
    assert_eq!(
        state.handle_click_in_surface(400.0, 415.0, 1000.0, 700.0, t_armed),
        Some(TrustedPromptDecision::WhileInUse)
    );

    // Guest AppBar hit testing aligned 1:1 with btvm_ui chrome.tril
    assert_eq!(hit_test_appbar(120.0, 20.0, 1000.0), AppBarHit::Drag);
    assert_eq!(
        hit_test_appbar(914.0, 20.0, 1000.0),
        AppBarHit::Button(AppBarButton::Minimize)
    );
    assert_eq!(
        hit_test_appbar(946.0, 20.0, 1000.0),
        AppBarHit::Button(AppBarButton::Maximize)
    );
    assert_eq!(
        hit_test_appbar(980.0, 20.0, 1000.0),
        AppBarHit::Button(AppBarButton::Close)
    );
    assert_eq!(hit_test_appbar(120.0, 45.0, 1000.0), AppBarHit::None);

    // 8-direction resize border hit testing
    assert_eq!(
        hit_test_resize_border(3.0, 3.0, 1000.0, 700.0),
        Some(WinitResizeDir::NorthWest)
    );
    assert_eq!(
        hit_test_resize_border(997.0, 3.0, 1000.0, 700.0),
        Some(WinitResizeDir::NorthEast)
    );
    assert_eq!(
        hit_test_resize_border(3.0, 697.0, 1000.0, 700.0),
        Some(WinitResizeDir::SouthWest)
    );
    assert_eq!(
        hit_test_resize_border(997.0, 697.0, 1000.0, 700.0),
        Some(WinitResizeDir::SouthEast)
    );
    assert_eq!(
        hit_test_resize_border(500.0, 2.0, 1000.0, 700.0),
        Some(WinitResizeDir::North)
    );
    assert_eq!(
        hit_test_resize_border(500.0, 697.0, 1000.0, 700.0),
        Some(WinitResizeDir::South)
    );
    assert_eq!(
        hit_test_resize_border(2.0, 300.0, 1000.0, 700.0),
        Some(WinitResizeDir::West)
    );
    assert_eq!(
        hit_test_resize_border(997.0, 300.0, 1000.0, 700.0),
        Some(WinitResizeDir::East)
    );
    assert_eq!(hit_test_resize_border(12.0, 20.0, 1000.0, 700.0), None);
}

#[test]
fn font_cache_decodes_24bit_style_and_letter_spacing() {
    let mut cache = FontCache::new();
    let tight = cache.measure_text("BTVM", 24, 1 + 2 * 8 + 132 * 1024);
    let wide = cache.measure_text("BTVM", 24, 1 + 2 * 8 + 20 * 1024);
    assert!(wide.width_px >= tight.width_px);
    let raster = cache.rasterize_text("OK", 16, 0xEC48_99FF, 2 + 8 + 2 * 64);
    assert!(raster.width > 0 && raster.height > 0);
}

#[test]
fn resize_events_coalesce_and_track_polled_sequence() {
    use std::collections::VecDeque;

    let shared = crate::SharedGuiState::new();
    shared
        .mailbox
        .lock()
        .unwrap()
        .queues
        .insert(1, VecDeque::new());

    let s1 = shared.push_resize_event(
        1,
        crate::GuiEvent {
            kind: crate::GuiEventKind::Resized,
            params: [700, 420, 1000, 0, 0, 0],
            timestamp_ms: 10,
        },
    );
    let s2 = shared.push_resize_event(
        1,
        crate::GuiEvent {
            kind: crate::GuiEventKind::Resized,
            params: [800, 500, 1250, 0, 0, 0],
            timestamp_ms: 20,
        },
    );
    assert_eq!((s1, s2), (1, 2));
    assert_eq!(shared.polled_resize_seq(1), 0);

    let (events, remaining) = shared.poll_events(1, 16).unwrap().unwrap();
    assert_eq!(remaining, 0);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].params[0], 800);
    assert_eq!(events[0].params[1], 500);
    assert_eq!(events[0].params[2], 1250);
    assert_eq!(shared.polled_resize_seq(1), 2);
}

#[test]
fn pointer_move_events_coalesce_only_when_adjacent() {
    use std::collections::VecDeque;

    let shared = crate::SharedGuiState::new();
    shared
        .mailbox
        .lock()
        .unwrap()
        .queues
        .insert(1, VecDeque::new());

    shared.push_event(
        1,
        crate::GuiEvent {
            kind: crate::GuiEventKind::PointerMove,
            params: [10, 20, 0, 0, 0, 0],
            timestamp_ms: 1,
        },
    );
    shared.push_event(
        1,
        crate::GuiEvent {
            kind: crate::GuiEventKind::PointerMove,
            params: [30, 40, 0, 0, 0, 0],
            timestamp_ms: 2,
        },
    );
    shared.push_event(
        1,
        crate::GuiEvent {
            kind: crate::GuiEventKind::PointerButton,
            params: [0, 1, 30, 40, 0, 0],
            timestamp_ms: 3,
        },
    );
    shared.push_event(
        1,
        crate::GuiEvent {
            kind: crate::GuiEventKind::PointerMove,
            params: [50, 60, 0, 0, 0, 0],
            timestamp_ms: 4,
        },
    );

    let (events, remaining) = shared.poll_events(1, 16).unwrap().unwrap();
    assert_eq!(remaining, 0);
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].kind, crate::GuiEventKind::PointerMove);
    assert_eq!(events[0].params[0], 30);
    assert_eq!(events[1].kind, crate::GuiEventKind::PointerButton);
    assert_eq!(events[2].kind, crate::GuiEventKind::PointerMove);
    assert_eq!(events[2].params[0], 50);
}

#[test]
fn wgpu_pipelines_validate_bind_group_and_wgsl() {
    crate::renderer::validate_pipelines_on_adapter();
}

#[test]
fn shared_gui_state_prompt_wake_sets_and_clears_atomically() {
    use std::sync::atomic::Ordering;

    let shared = crate::SharedGuiState::new();
    assert!(!shared.prompt_wake.load(Ordering::Acquire));
    shared.prompt_wake.store(true, Ordering::Release);
    assert!(shared.prompt_wake.swap(false, Ordering::AcqRel));
    assert!(!shared.prompt_wake.load(Ordering::Acquire));
}

#[test]
fn pick_present_mode_prefers_mailbox_for_vsync_and_falls_back_to_fifo() {
    use crate::renderer::pick_present_mode;

    let mut caps = wgpu::SurfaceCapabilities {
        formats: vec![wgpu::TextureFormat::Bgra8Unorm],
        format_capabilities: vec![],
        present_modes: vec![wgpu::PresentMode::Mailbox, wgpu::PresentMode::Fifo],
        alpha_modes: vec![wgpu::CompositeAlphaMode::Opaque],
        usages: wgpu::TextureUsages::RENDER_ATTACHMENT,
    };
    assert_eq!(pick_present_mode(&caps, true), wgpu::PresentMode::Mailbox);
    assert_eq!(
        pick_present_mode(&caps, false),
        wgpu::PresentMode::AutoNoVsync
    );

    caps.present_modes = vec![wgpu::PresentMode::Fifo];
    assert_eq!(pick_present_mode(&caps, true), wgpu::PresentMode::Fifo);

    caps.present_modes = vec![wgpu::PresentMode::Immediate];
    assert_eq!(pick_present_mode(&caps, true), wgpu::PresentMode::AutoVsync);
}

#[test]
fn fractional_dpi_viewport_projection_eliminates_subpixel_jitter() {
    use crate::renderer::{physical_to_guest_logical, physical_to_viewport_logical};

    let scale = 1.5;
    let x = 240.0_f32;
    for phys in [900_u32, 901, 902] {
        let vp_w = physical_to_viewport_logical(phys, scale);
        let mapped_phys_x = (x / vp_w) * (phys as f32);
        assert!(
            (mapped_phys_x - x * (scale as f32)).abs() < 1e-4,
            "phys={phys} vp_w={vp_w} mapped={mapped_phys_x}"
        );
        let guest_w = physical_to_guest_logical(phys, scale) as f32;
        assert!(guest_w >= vp_w, "guest_w={guest_w} < vp_w={vp_w}");
    }
}

#[test]
fn oversized_swapchain_helpers_cover_monitor_and_grow_in_chunks() {
    use crate::renderer::{compute_oversized_backing_size, grow_oversized_backing_size};

    assert_eq!(
        compute_oversized_backing_size(900, 600, 1920, 1080, 16384),
        (1920, 1080)
    );
    assert_eq!(
        compute_oversized_backing_size(900, 600, 5120, 2880, 16384),
        (3840, 2160)
    );
    assert_eq!(
        compute_oversized_backing_size(2400, 1200, 1920, 1080, 16384),
        (2400, 1200)
    );
    assert_eq!(
        grow_oversized_backing_size(1930, 1080, 1920, 1080, 16384),
        (2304, 1080)
    );
    assert_eq!(
        grow_oversized_backing_size(2560, 1440, 1920, 1080, 16384),
        (2816, 1792)
    );
    assert_eq!(
        grow_oversized_backing_size(9000, 1000, 1920, 1080, 8192),
        (8192, 1080)
    );
}

#[cfg(target_os = "windows")]
#[test]
fn dx12_directcomposition_surface_resizes_and_presents_cleanly() {
    use std::sync::{Arc, Mutex};

    use winit::application::ApplicationHandler;
    use winit::event::WindowEvent;
    use winit::event_loop::{ActiveEventLoop, EventLoop};
    use winit::platform::windows::{
        CornerPreference, EventLoopBuilderExtWindows, WindowAttributesExtWindows,
    };
    use winit::window::{WindowAttributes, WindowId};

    use crate::renderer::{Wgpu2dRenderer, configure_instance_descriptor};

    struct TestHandler {
        results: Vec<Result<(), crate::GuiError>>,
        configure_count_after_drag: Option<usize>,
        configure_count_after_grow: Option<usize>,
        logical_size_after_720x480: Option<(i64, i64)>,
        target_created: bool,
    }

    impl ApplicationHandler for TestHandler {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            let attrs = WindowAttributes::default()
                .with_title("btvm_dcomp_resize_test")
                .with_visible(false)
                .with_decorations(false)
                .with_transparent(false)
                .with_no_redirection_bitmap(true)
                .with_undecorated_shadow(true)
                .with_corner_preference(CornerPreference::Round);
            let win = Arc::new(
                event_loop
                    .create_window(attrs)
                    .expect("create hidden test window"),
            );
            let mut desc = wgpu::InstanceDescriptor::new_with_display_handle(Box::new(
                event_loop.owned_display_handle(),
            ));
            let dx12_visual = configure_instance_descriptor(&mut desc);
            let instance = wgpu::Instance::new(desc);
            let mut renderer = Wgpu2dRenderer::new(instance, dx12_visual);
            let create_res = renderer.create_window_target(1, Arc::clone(&win), true, false);
            assert!(create_res.is_ok(), "create_window_target: {create_res:?}");
            assert_eq!(renderer.target_configure_count(1), Some(1));
            self.target_created = true;

            let stage_res = renderer.stage_frame(
                1,
                vec![
                    DrawCmd::Clear { rgba: 0xFEF7_FFFF },
                    DrawCmd::FillRect {
                        x: 0,
                        y: 0,
                        w: 400,
                        h: 40,
                        rgba: 0x6750_A4FF,
                        radius: 0,
                    },
                ],
            );
            assert!(stage_res.is_ok(), "stage_frame: {stage_res:?}");

            let fonts = Mutex::new(FontCache::new());
            for (w, h) in [
                (601_u32, 401_u32),
                (602, 402),
                (917, 613),
                (483, 319),
                (720, 480),
            ] {
                renderer.resize_target(1, w, h, 1.5);
                self.results
                    .push(renderer.present_frame_with_overlay(1, None, &fonts));
            }
            self.configure_count_after_drag = renderer.target_configure_count(1);
            self.logical_size_after_720x480 = renderer.target_logical_size(1);

            renderer.resize_target(1, 4096, 2304, 1.5);
            self.results
                .push(renderer.present_frame_with_overlay(1, None, &fonts));
            self.configure_count_after_grow = renderer.target_configure_count(1);

            renderer.remove_target(1);
            drop(win);
            event_loop.exit();
        }

        fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
    }

    let event_loop = EventLoop::builder()
        .with_any_thread(true)
        .build()
        .expect("build winit test event loop");
    let mut handler = TestHandler {
        results: Vec::new(),
        configure_count_after_drag: None,
        configure_count_after_grow: None,
        logical_size_after_720x480: None,
        target_created: false,
    };
    let _ = event_loop.run_app(&mut handler);
    assert!(handler.target_created);
    assert_eq!(handler.results.len(), 6);
    for (idx, res) in handler.results.iter().enumerate() {
        assert!(res.is_ok(), "resize+present step {idx} failed: {res:?}");
    }
    assert_eq!(handler.configure_count_after_drag, Some(1));
    assert_eq!(handler.logical_size_after_720x480, Some((480, 320)));
    assert_eq!(handler.configure_count_after_grow, Some(2));
}
