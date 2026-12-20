//! AMD's live readings are separate from logical processor utilization.
//! Keep physical core detail and identification out of the default grid.
use super::hw_grid;
use crate::{
    theme::tokens,
    ufmt,
    widgets::{dim, kv, mono_font},
};
use eframe::egui::{self, RichText, Ui};
use flanager_proto::{PawnIoStats, Reading, RyzenStats};

fn limit_text(value: Option<f32>, limit: Option<f32>, unit: &str) -> Option<String> {
    let v = value?;
    Some(match limit {
        Some(l) => format!("{v:.1} / {l:.0} {unit}"),
        None => format!("{v:.1} {unit}"),
    })
}

pub(super) fn cpu(
    ui: &mut Ui,
    stats: &RyzenStats,
    pawnio: Option<&PawnIoStats>,
    service: bool,
    height: &mut f32,
) {
    ui.add_space(6.0);
    ui.separator();
    let source = if pawnio.is_some() {
        "AMD Ryzen \u{b7} PawnIO"
    } else {
        "AMD Ryzen"
    };
    heading(ui, source, service);
    if stats.live_supported {
        super::live_section(ui, height, |ui| {
            hw_grid(ui, "ryzen-live", |ui| {
                if let Some(extra) = pawnio {
                    if stats.ppt_watts.value.is_none()
                        && let Some(w) = extra.package_watts
                    {
                        kv(ui, "Package power", format!("{w:.1} W"));
                    }
                    if let Some(v) = extra.core_voltage {
                        kv(ui, "Core voltage (SVI2)", format!("{v:.3} V"));
                    }
                }
                if let Some(peak) = stats.peak_mhz {
                    kv(ui, "Peak effective clock", format!("{peak:.0} MHz"));
                }
                if let Some(fabric) = stats.fabric_mhz {
                    kv(ui, "Fabric clock", format!("{fabric:.0} MHz"));
                }
                for (name, Reading { value, limit }, unit) in [
                    ("Package power (PPT)", &stats.ppt_watts, "W"),
                    ("Sustained current (TDC)", &stats.tdc_amps, "A"),
                    ("Peak current (EDC)", &stats.edc_amps, "A"),
                ] {
                    if let Some(text) = limit_text(*value, *limit, unit) {
                        kv(ui, name, text);
                    }
                }
                for (name, v) in [
                    ("Avg. core voltage", stats.average_voltage),
                    ("Peak core voltage", stats.peak_voltage),
                    ("SoC voltage", stats.soc_voltage),
                ] {
                    if let Some(v) = v {
                        kv(ui, name, format!("{v:.3} V"));
                    }
                }
                for (name, v) in [
                    ("Core power", stats.core_watts),
                    ("SoC power", stats.soc_watts),
                ] {
                    if let Some(v) = v {
                        kv(ui, name, format!("{v:.1} W"));
                    }
                }
            })
        });
        if !stats.cores.is_empty() {
            ui.collapsing("Physical cores", |ui| {
                let cores = &stats.cores;
                let show_power = pawnio.is_some_and(|p| p.core_watts.iter().any(Option::is_some));
                let visible = [
                    true,
                    cores.iter().any(|c| c.current_mhz.is_some()),
                    cores.iter().any(|c| c.effective_mhz.is_some()),
                    cores.iter().any(|c| c.active_pct.is_some()),
                    cores.iter().any(|c| c.temperature_c.is_some()),
                    show_power,
                ];
                if visible[2] || visible[3] {
                    ui.label(dim("Clocks in MHz. Active shows time in C0."));
                }
                egui::Grid::new(("ryzen-cores", visible))
                    .min_col_width(18.0)
                    .spacing([8.0, 4.0])
                    .show(ui, |ui| {
                        let clock = if visible[2] || visible[3] {
                            "Clock"
                        } else {
                            "Clock (MHz)"
                        };
                        for (label, show) in ["Core", clock, "Effective", "Active", "Temp", "Watts"]
                            .into_iter()
                            .zip(visible)
                        {
                            if show {
                                ui.label(dim(label));
                            }
                        }
                        ui.end_row();
                        for (i, c) in cores.iter().enumerate() {
                            let watts = pawnio.and_then(|p| p.core_watts.get(i).copied().flatten());
                            let mhz = |v: f32| format!("{v:.0}");
                            for (text, show) in [
                                i.to_string(),
                                ufmt::opt(c.current_mhz, mhz),
                                ufmt::opt(c.effective_mhz, mhz),
                                ufmt::opt(c.active_pct, ufmt::pct),
                                ufmt::opt(c.temperature_c, ufmt::temp),
                                ufmt::opt(watts, |w| format!("{w:.2}")),
                            ]
                            .into_iter()
                            .zip(visible)
                            {
                                if show {
                                    ui.label(RichText::new(text).font(mono_font(12.0)));
                                }
                            }
                            ui.end_row();
                        }
                    });
            });
        }
    } else {
        ui.label(dim(
            "This CPU reports hardware details only. Live Ryzen readings are unavailable.",
        ));
    }
    let info = &stats.info;
    egui::CollapsingHeader::new("Platform and cache")
        .default_open(!stats.live_supported)
        .id_salt(("ryzen-platform", stats.live_supported))
        .show(ui, |ui| {
            hw_grid(ui, "ryzen-info", |ui| {
                if !info.socket.is_empty() {
                    kv(ui, "Package", info.socket.as_str());
                }
                if !info.chipset.is_empty() {
                    kv(ui, "Chipset", info.chipset.as_str());
                }
                if let (Some(f), Some(m), Some(s)) = (info.family, info.model, info.stepping) {
                    kv(ui, "Family / model / step", format!("{f} / {m} / {s}"));
                }
                for (name, size) in ["L1 data per core", "L1 code per core", "L2 per core", "L3"]
                    .into_iter()
                    .zip(info.cache_kib)
                {
                    if let Some(kib) = size {
                        kv(ui, name, ufmt::cap(u64::from(kib) * 1024));
                    }
                }
            });
        });
}

fn heading(ui: &mut Ui, source: &str, service: bool) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(source).color(tokens().text));
        if service {
            ui.label(dim("Local service"));
        }
    });
}

pub(super) fn linux(
    ui: &mut Ui,
    stats: &flanager_proto::LinuxCpu,
    service: bool,
    height: &mut f32,
) {
    ui.add_space(6.0);
    ui.separator();
    heading(ui, "Linux CPU sensors", service);
    super::live_section(ui, height, |ui| {
        hw_grid(ui, "linux-cpu-live", |ui| {
            for (name, value) in [
                ("Package power", stats.package_watts),
                ("Core power", stats.core_watts),
                ("SoC power", stats.soc_watts),
            ] {
                if let Some(w) = value {
                    kv(ui, name, format!("{w:.1} W"));
                }
            }
            for (name, value) in [
                ("Core voltage (SVI2)", stats.core_voltage),
                ("SoC voltage", stats.soc_voltage),
            ] {
                if let Some(v) = value {
                    kv(ui, name, format!("{v:.3} V"));
                }
            }
        })
    });
    if stats.cores.is_empty() {
        return;
    }
    let clocks = stats.cores.iter().any(|c| c.current_mhz.is_some());
    let temps = stats.cores.iter().any(|c| c.temperature_c.is_some());
    let multiple = stats
        .cores
        .iter()
        .any(|c| c.package != stats.cores[0].package);
    ui.collapsing("Physical cores",|ui|{
        egui::Grid::new("linux-cores").show(ui,|ui|{
            ui.label(dim("Core"));
            if clocks {ui.label(dim("Clock (MHz)")).on_hover_text("CPUFreq scaling clock for one thread of each physical core. May reflect the requested frequency.");}
            if temps {ui.label(dim("Temp"));}
            ui.end_row();
            for c in &stats.cores {
                let key=if multiple {format!("{} / {}",c.package,c.core)} else {c.core.to_string()};
                ui.label(RichText::new(key).font(mono_font(12.0)));
                if clocks {ui.label(RichText::new(ufmt::opt(c.current_mhz,|v|format!("{v:.0}"))).font(mono_font(12.0)));}
                if temps {ui.label(RichText::new(ufmt::opt(c.temperature_c,ufmt::temp)).font(mono_font(12.0)));}
                ui.end_row();
            }
        });
    });
}

pub(super) fn memory(ui: &mut Ui, stats: &RyzenStats) {
    let info = &stats.info;
    if let Some(mhz) = info.memory_mhz {
        kv(ui, "Memory clock", format!("{mhz} MHz"));
    }
    if let Some([cl, rcd, rp, ras]) = info.timings {
        kv(
            ui,
            "CL / tRCDRD / tRP / tRAS",
            format!("{cl}-{rcd}-{rp}-{ras}"),
        );
    }
    if let Some(mv) = info.memory_mv {
        kv(ui, "DRAM VDDIO", format!("{:.3} V", f32::from(mv) / 1000.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flanager_proto::{RyzenCore, RyzenInfo};

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    #[ignore = "requires an interactive account and a running local service on Ryzen hardware"]
    fn local_service_renders_live_readings() {
        use flanager_collect::{Collector, CollectorConfig, DockerEndpoint, SystemCollector};
        use std::time::{Duration, Instant};
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx);
        let mut source = SystemCollector::new(CollectorConfig {
            host_id: "local".into(),
            docker: DockerEndpoint::Disabled,
        });
        let start = Instant::now();
        let mut previous = None;
        while start.elapsed() < Duration::from_secs(18) {
            let d = source.sample_detail();
            if let Some(stats) = d.ryzen.as_deref()
                && stats.live_supported
            {
                assert!(d.local_sensor_service);
                assert!(d.pawnio.is_some());
                let id = d.summary.ryzen_sample_id.expect("live observation ID");
                assert!(d.summary.cpu_temp_c.is_some());
                let frame = || {
                    ctx.run(Default::default(), |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            cpu(
                                ui,
                                stats,
                                d.pawnio.as_deref(),
                                d.local_sensor_service,
                                &mut 0.,
                            );
                        });
                    })
                };
                let _ = frame();
                let text = frame()
                    .shapes
                    .into_iter()
                    .filter_map(|s| match s.shape {
                        egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    text.contains("Local service") && text.contains("Physical cores"),
                    "{text}"
                );
                if previous != Some(id) {
                    println!(
                        "Sample {id}, temperature {:?}, {} cores, {text}",
                        d.summary.cpu_temp_c,
                        stats.cores.len()
                    );
                    if previous.is_some() {
                        return;
                    }
                    previous = Some(id);
                }
            }
            std::thread::sleep(Duration::from_millis(450));
        }
        panic!("no second local sensor observation");
    }

    #[test]
    fn hardware_shows_live_or_static_properties_at_narrow_card_width() {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx);
        let render = |data: &RyzenStats, extra: Option<&PawnIoStats>| {
            let frame = || {
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(336.0, 720.0),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            ui.set_width(320.0);
                            cpu(ui, data, extra, true, &mut 0.);
                            hw_grid(ui, "test-ram", |ui| memory(ui, data));
                        });
                    },
                )
            };
            let _ = frame();
            frame()
                .shapes
                .into_iter()
                .filter_map(|s| match s.shape {
                    egui::Shape::Text(t) => {
                        assert!(
                            t.visual_bounding_rect().right() <= 332.0,
                            "{:?} {}",
                            t.visual_bounding_rect(),
                            t.galley.text()
                        );
                        Some(t.galley.text().to_owned())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut stats = RyzenStats {
            info: RyzenInfo {
                socket: "Socket AM4".into(),
                timings: Some([16, 20, 20, 38]),
                ..Default::default()
            },
            ..Default::default()
        };
        let basic = render(&stats, None);
        assert!(
            basic.contains("Socket AM4") && basic.contains("16-20-20-38"),
            "{basic}"
        );
        assert!(!basic.contains("Physical cores"));
        stats.live_supported = true;
        stats.cores.push(RyzenCore::default());
        stats.ppt_watts = Reading {
            value: Some(50.0),
            limit: Some(142.0),
        };
        let live = render(&stats, None);
        assert!(
            live.contains("Physical cores") && live.contains("50.0 / 142 W"),
            "{live}"
        );
        assert!(!live.contains("unavailable"));
        assert!(live.contains("Local service"));
        stats.cores[0] = RyzenCore {
            current_mhz: Some(4250.),
            effective_mhz: Some(2500.),
            active_pct: Some(100.),
            temperature_c: Some(73.),
        };
        let extra = PawnIoStats {
            package_watts: Some(50.5),
            core_watts: vec![Some(12.35)],
            ..Default::default()
        };
        ctx.memory_mut(|m| m.set_everything_is_visible(true));
        let full = render(&stats, Some(&extra));
        assert!(
            full.contains("12.35") && full.contains("2500") && full.contains("4250"),
            "{full}"
        );
        assert!(full.contains("PPT") && !full.contains("50.5 W"));
        ctx.memory_mut(|m| m.set_everything_is_visible(false));
        stats.ppt_watts = Reading::default();
        let fallback = render(
            &stats,
            Some(&PawnIoStats {
                package_watts: Some(33.25),
                core_voltage: Some(1.125),
                ..Default::default()
            }),
        );
        assert!(fallback.contains("PawnIO") && fallback.contains("1.125 V"));
        assert!(fallback.contains("Package power") && !fallback.contains("PPT"));
    }

    #[test]
    fn missing_power_is_not_zero_or_a_limit() {
        assert_eq!(super::limit_text(None, Some(142.0), "W"), None);
        assert_eq!(
            super::limit_text(Some(47.3), Some(142.0), "W").unwrap(),
            "47.3 / 142 W"
        );
        assert_eq!(super::limit_text(Some(0.0), None, "A").unwrap(), "0.0 A");
    }
}
