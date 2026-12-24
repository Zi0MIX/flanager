use super::*;
use flanager_proto::{
    GpuStats, HostStaticInfo, NetStats,
    config::{HostEntry, Theme},
};

fn host() -> HostState {
    let mut state = HostState::new(
        HostEntry {
            id: "host".into(),
            display: "host".into(),
            tags: vec![],
            endpoints: vec![],
            linked_guests: vec![],
        },
        true,
        10,
    );
    state.info = Some(HostStaticInfo {
        host_id: "host".into(),
        hostname: "host".into(),
        os_kind: OsKind::Windows,
        os_version: "Windows 11".into(),
        kernel_version: "10".into(),
        cpu_model: "Desktop".into(),
        physical_cores: 8,
        logical_cores: 16,
        total_mem_bytes: 1 << 30,
        total_swap_bytes: 0,
        gpu_names: vec![],
        agent_version: "test".into(),
        update: None,
        addresses: vec![],
        restart: None,
    });
    state
}

fn detail() -> HostDetail {
    HostDetail {
        networks: (0..7)
            .map(|i| NetStats {
                name: format!("eth{i}"),
                ..Default::default()
            })
            .collect(),
        cpu_per_core_pct: vec![0.; 16],
        gpus: vec![GpuStats {
            name: "GPU 1".into(),
            unattributed_util_pct: Some(50.),
            ..Default::default()
        }],
        notes: vec!["GPU activity could not be attributed to host processes.".into()],
        ..Default::default()
    }
}

fn context() -> egui::Context {
    let ctx = egui::Context::default();
    crate::theme::install_fonts(&ctx);
    crate::theme::apply(&ctx, Theme::Dark);
    ctx
}

fn frame(
    ctx: &egui::Context,
    state: &HostState,
    hw: &mut Hardware,
    d: &HostDetail,
    width: f32,
    dy: f32,
    top: f32,
) -> Vec<(String, f32)> {
    let mut raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(width, 420.),
        )),
        ..Default::default()
    };
    raw.events
        .push(egui::Event::PointerMoved(egui::pos2(width - 80., 300.)));
    if dy != 0. {
        raw.events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0., dy),
            modifiers: Default::default(),
        });
    }
    let out = ctx.run(raw, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            if top > 0. {
                ui.add_space(top);
            }

            hardware_tab(ui, state, Some(&d.summary), Some(d), hw);
        });
    });
    out.shapes
        .into_iter()
        .filter_map(|s| match s.shape {
            egui::Shape::Text(t) => Some((
                t.galley.text().to_owned(),
                t.visual_bounding_rect().center().y,
            )),
            _ => None,
        })
        .collect()
}

#[test]
fn live_refresh_keeps_the_same_network_row_in_place() {
    for width in [620., 1040., 1580.] {
        let ctx = context();
        let s = host();
        let mut hw = Hardware::default();
        let mut d = detail();
        let mut show = |d: &HostDetail, dy, top| {
            frame(&ctx, &s, &mut hw, d, width, dy, top)
                .into_iter()
                .find(|(k, _)| k == "eth2")
                .map(|(_, y)| y)
        };
        // Lay out the grids, then scroll to the end and let wheel inertia settle.
        for _ in 0..3 {
            show(&d, 0., 0.);
        }
        for _ in 0..14 {
            show(&d, -95., 0.);
        }
        for _ in 0..48 {
            show(&d, 0., 0.);
        }
        let initial = show(&d, 0., 0.).expect("network should be visible");
        // Test the first paint and the next one. An offset clamped by egui
        // changes the following frame even if the first one looks correct.
        d.notes.clear();
        for _ in 0..2 {
            assert_eq!(show(&d, 0., 0.), Some(initial));
        }
        d.notes = detail().notes;
        d.gpus[0].unattributed_util_pct = None;
        for top in [0., 0., 36., 0.] {
            assert_eq!(show(&d, 0., top), Some(initial));
        }
        assert_eq!(show(&detail(), 0., 0.), Some(initial));
        show(&d, 35., 0.);
        assert!(show(&d, 0., 0.).unwrap() > initial, "wheel must still work");
    }
}

#[test]
fn missing_cpu_sample_preserves_layout_without_retaining_values() {
    let ctx = context();
    let s = host();
    let mut hw = Hardware::default();
    let mut d = detail();
    d.ryzen = Some(Box::new(flanager_proto::RyzenStats {
        live_supported: true,
        peak_mhz: Some(4321.),
        soc_watts: Some(12.),
        ..Default::default()
    }));
    let mut show = |d: &HostDetail, dy| frame(&ctx, &s, &mut hw, d, 1040., dy, 0.);
    for _ in 0..3 {
        show(&d, 0.);
    }
    for _ in 0..14 {
        show(&d, -95.);
    }
    for _ in 0..48 {
        show(&d, 0.);
    }
    let position = |rows: &[(String, f32)]| rows.iter().find(|(k, _)| k == "eth2").unwrap().1;
    let initial = position(&show(&d, 0.));
    d.ryzen.as_mut().unwrap().soc_watts = None;
    assert_eq!(position(&show(&d, 0.)), initial);
    d.ryzen = None;
    d.notes.push("Ryzen: waiting for service".into());
    assert_eq!(position(&show(&d, 0.)), initial);
    for _ in 0..14 {
        show(&d, 95.);
    }
    for _ in 0..48 {
        show(&d, 0.);
    }
    let top = show(&d, 0.);
    assert!(top.iter().any(|(k, _)| k.contains("waiting for service")));
    assert!(!top.iter().any(|(k, _)| k.contains("4321")));
    assert_eq!(hw.offset, 0.);
    assert_eq!(hw.heights[1], 0.);
}
