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

            hardware_tab(ui, state, Some(&d.summary), Some(d), &[], hw);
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

/// Every text of the tab for `d`, with where it is drawn, in a window tall
/// enough to show all of it.
fn texts(d: &HostDetail, width: f32) -> Vec<(String, egui::Pos2)> {
    texts_marked(d, width, &[])
}

/// The same while `found` needs attention.
fn texts_marked(d: &HostDetail, width: f32, found: &[Finding]) -> Vec<(String, egui::Pos2)> {
    let ctx = context();
    let s = host();
    let mut hw = Hardware::default();
    let mut out = None;
    // The columns settle on their widths in the first frames.
    for _ in 0..3 {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 2400.),
            )),
            ..Default::default()
        };
        out = Some(ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                hardware_tab(ui, &s, Some(&d.summary), Some(d), found, &mut hw);
            });
        }));
    }
    out.unwrap()
        .shapes
        .into_iter()
        .filter_map(|s| match s.shape {
            egui::Shape::Text(t) => Some((
                t.galley.text().to_owned(),
                t.visual_bounding_rect().center(),
            )),
            _ => None,
        })
        .collect()
}

fn find(texts: &[(String, egui::Pos2)], text: &str) -> egui::Pos2 {
    let mut found = texts.iter().filter(|(k, _)| k == text);
    let at = found.next().unwrap_or_else(|| panic!("{text:?} missing"));
    assert!(found.next().is_none(), "{text:?} is drawn twice");
    at.1
}

fn cards(n: usize) -> Vec<GpuStats> {
    (0..n)
        .map(|i| GpuStats {
            name: format!("Card {i}"),
            util_pct: Some(50.),
            vram_used_bytes: Some(8 << 30),
            vram_total_bytes: Some(24 << 30),
            temp_c: Some(60. + i as f32),
            power_watts: Some(300.),
            ..Default::default()
        })
        .collect()
}

fn disks(n: usize) -> Vec<flanager_proto::DiskStats> {
    (0..n)
        .map(|i| flanager_proto::DiskStats {
            device: format!("disk{i:02}"),
            read_bps: 1 << 20,
            write_bps: 1 << 20,
            busy_pct: Some(10.),
            temp_c: Some(35.),
            ..Default::default()
        })
        .collect()
}

#[test]
fn the_arrangement_follows_what_the_host_has_most_of() {
    let shape = |gpus, n| {
        Shape::of(&HostDetail {
            gpus: cards(gpus),
            disks: disks(n),
            ..Default::default()
        })
    };
    assert_eq!(shape(1, 0), Shape::Standard);
    assert_eq!(shape(1, MANY_DISKS), Shape::Standard);
    assert_eq!(shape(1, MANY_DISKS + 1), Shape::ManyDrives);
    assert_eq!(shape(0, 1), Shape::ManyDrives);
    assert_eq!(shape(2, 1), Shape::MultiGpu);
    // Cards come first: their table has the width, the disks keep their own.
    assert_eq!(shape(8, 24), Shape::MultiGpu);
}

#[test]
fn several_cards_share_one_table_under_their_totals() {
    for width in [620., 1040., 1580.] {
        for n in [2, 4, 8] {
            let mut d = detail();
            d.gpus = cards(n);
            let all = texts(&d, width);
            find(&all, &format!("GPU ×{n}"));
            assert!(!all.iter().any(|(k, _)| k == "GPU"), "no single card block");
            let totals = &all
                .iter()
                .find(|(k, _)| k.starts_with("Total util"))
                .expect("totals of the cards")
                .0;
            assert!(totals.contains(&ufmt::pct(50. * n as f32)), "{totals}");
            assert!(
                totals.contains(&format!("{:.0} W", 300. * n as f32)),
                "{totals}"
            );
            // One line a card, evenly spaced and in one column.
            let rows: Vec<egui::Pos2> = (0..n).map(|i| find(&all, &format!("Card {i}"))).collect();
            for pair in rows.windows(2) {
                // The names differ by a digit, and so by a pixel in width.
                assert!((pair[0].x - pair[1].x).abs() < 3., "{rows:?}");
                assert!((pair[1].y - pair[0].y - 20.).abs() < 0.01, "{rows:?}");
            }
            // A reading that goes missing leaves a dash in its place and
            // moves nothing under the table.
            let network = find(&all, "eth2");
            for g in &mut d.gpus {
                g.temp_c = None;
                g.power_watts = None;
                g.vram_used_bytes = None;
            }
            let bare = texts(&d, width);
            assert_eq!(find(&bare, "eth2"), network);
            assert_eq!(find(&bare, "Card 1"), rows[1]);
            assert!(!bare.iter().any(|(k, _)| k.ends_with(" W")));
        }
    }
}

#[test]
fn a_card_far_above_the_others_stands_out() {
    let level = |temps: &[f32]| gpu_heat(&temps.iter().copied().map(Some).collect::<Vec<_>>());
    assert_eq!(level(&[60., 61., 62., 63.]), [None; 4]);
    assert_eq!(
        level(&[60., 61., 62., 76.]),
        [None, None, None, Some(Severity::Warn)]
    );
    assert_eq!(
        level(&[70., 81., 93.]),
        [None, Some(Severity::Warn), Some(Severity::Bad)]
    );
    // Two cards have no usual temperature to stand out from.
    assert_eq!(level(&[40., 70.]), [None; 2]);
    assert_eq!(
        gpu_heat(&[None, Some(95.)]),
        [None, Some(Severity::Bad)],
        "a card without a reading has no level"
    );
}

#[test]
fn many_drives_get_one_table_across_the_tab() {
    for (width, sides) in [(620., 1), (1040., 2), (1580., 2)] {
        for n in [7, 12, 24] {
            let mut d = detail();
            d.gpus.clear();
            d.notes.clear();
            d.disks = disks(n);
            d.sensors = vec![flanager_proto::TempSensor {
                label: "board".into(),
                temp_c: 40.,
            }];
            let all = texts(&d, width);
            assert!(
                !all.iter().any(|(k, _)| k.starts_with("GPU")),
                "a host without cards has no block for them"
            );
            find(&all, &format!("Block devices ×{n}"));
            let headings = all.iter().filter(|(k, _)| k == "DEV").count();
            assert_eq!(headings, sides, "{width} wide");
            let rows: Vec<egui::Pos2> =
                (0..n).map(|i| find(&all, &format!("disk{i:02}"))).collect();
            // Each side holds its share of the devices, one line each.
            let per_side = n.div_ceil(sides);
            for (i, at) in rows.iter().enumerate() {
                let first = rows[i % per_side];
                assert_eq!(at.y, first.y, "disk {i} of {n}, {width} wide");
                assert_eq!(at.x > first.x, i >= per_side);
            }
            for pair in rows[..per_side].windows(2) {
                assert!((pair[1].y - pair[0].y - LINE).abs() < 0.01, "{rows:?}");
            }
            // Readings that go missing change no line's place.
            let sensors = find(&all, "board");
            for disk in &mut d.disks {
                disk.temp_c = None;
                disk.busy_pct = None;
            }
            let bare = texts(&d, width);
            assert_eq!(find(&bare, "board"), sensors);
            assert_eq!(find(&bare, "disk03"), rows[3]);
        }
    }
}

#[test]
fn a_few_disks_stay_with_their_mounts() {
    let mut d = detail();
    d.disks = disks(MANY_DISKS);
    let all = texts(&d, 1040.);
    find(&all, "Storage");
    find(&all, "GPU");
    assert!(!all.iter().any(|(k, _)| k.starts_with("Block devices")));
    assert_eq!(all.iter().filter(|(k, _)| k == "DEV").count(), 1);
}

#[test]
fn fan_clocks_and_power_limit_fill_slots_that_are_always_there() {
    let extra = flanager_proto::GpuExtra {
        fan_pct: Some(37.),
        fan_rpm: Some(1180),
        core_mhz: Some(2100.),
        mem_mhz: Some(7000.),
        power_limit_watts: Some(450.),
        engines: flanager_proto::GpuEngines {
            render: Some(14.),
            encode: Some(83.),
            ..Default::default()
        },
    };
    // One card: an older agent's leaves the slots empty, not out.
    let mut d = detail();
    d.gpus = cards(1);
    let old = texts(&d, 1040.);
    d.gpus[0].extra = extra;
    let new = texts(&d, 1040.);
    let labels = [
        "FAN",
        "3D",
        "COMPUTE",
        "COPY",
        "DECODE",
        "ENCODE",
        "CORE CLOCK",
        "MEMORY CLOCK",
        "POWER LIMIT",
        "eth2",
    ];
    for label in labels {
        assert_eq!(find(&old, label), find(&new, label), "{label}");
    }
    find(&old, "300 W");
    for value in [
        "37%",
        "14%",
        "83%",
        "2100 MHz",
        "7000 MHz",
        "450 W",
        "300 / 450 W",
    ] {
        find(&new, value);
    }
    // Without the share of its top speed, a fan shows its revolutions.
    d.gpus[0].extra.fan_pct = None;
    find(&texts(&d, 1040.), "1180 rpm");
    // A card with one engine for all video says so in the same places.
    d.gpus[0].extra.engines = flanager_proto::GpuEngines {
        video: Some(61.),
        ..Default::default()
    };
    let one = texts(&d, 1040.);
    // Both start at the left of the slot; their middles differ by length.
    for (video, apart) in [("VIDEO", "DECODE"), ("VIDEO PROC", "ENCODE")] {
        let (a, b) = (find(&one, video), find(&new, apart));
        assert!(a.y == b.y && (a.x - b.x).abs() < 20., "{video}");
    }
    find(&one, "61%");

    // Several cards: the clocks have a column each where there is room.
    d.gpus = cards(3);
    d.gpus[1].extra = extra;
    for (width, clocks) in [(620., false), (1580., true)] {
        let all = texts(&d, width);
        find(&all, "FAN");
        find(&all, "37%");
        find(&all, "300 / 450 W");
        assert_eq!(all.iter().any(|(k, _)| k == "CORE"), clocks, "{width}");
        assert_eq!(all.iter().any(|(k, _)| k == "2100 MHz"), clocks, "{width}");
        // So have the engines.
        assert_eq!(all.iter().any(|(k, _)| k == "ENC"), clocks, "{width}");
        assert_eq!(all.iter().any(|(k, _)| k == "83%"), clocks, "{width}");
        // Every card is still on its line.
        for i in 0..3 {
            find(&all, &format!("Card {i}"));
        }
    }
}

#[test]
fn findings_mark_their_block_and_move_nothing() {
    let mut d = detail();
    d.memory.total_bytes = 100;
    d.memory.used_bytes = 98;
    d.mounts = vec![flanager_proto::MountStats {
        mount_point: "/data".into(),
        used_bytes: 99,
        total_bytes: 100,
        ..Default::default()
    }];
    let finding = |target, brief: &str| Finding {
        severity: Severity::Warn,
        target,
        text: String::new(),
        brief: brief.into(),
    };
    let found = [
        finding(Target::Ram, "sustained 98%"),
        finding(Target::Gpu, "busy for 2m"),
        finding(Target::Storage, ""),
    ];
    // An empty text has no place to compare.
    let drawn = |all: Vec<(String, egui::Pos2)>| -> Vec<_> {
        all.into_iter()
            .filter(|(text, _)| !text.is_empty())
            .collect()
    };
    let calm = drawn(texts(&d, 1360.));
    let marked = drawn(texts_marked(&d, 1360., &found));
    let marks = ["sustained 98%", "busy for 2m", "1 nearly full"];
    for (mark, title) in marks.into_iter().zip(["Memory", "GPU", "Storage"]) {
        let (at, heading) = (find(&marked, mark), find(&marked, title));
        assert!(
            (at.y - heading.y).abs() < 3.,
            "{mark} is not in its heading"
        );
        assert!(at.x > heading.x);
    }
    let rest: Vec<_> = marked
        .into_iter()
        .filter(|(text, _)| !marks.contains(&text.as_str()))
        .collect();
    assert_eq!(rest, calm);
}
