//! AMD's live readings are separate from logical processor utilization:
//! what the package draws against its limits, then one line per physical
//! core. Linux hosts show what their kernel's sensors report the same way.
use super::KEY_W;
use crate::{
    theme::tokens,
    ufmt,
    views::capacity_color,
    widgets::{Gauge, LINE, block_title, cell_text, dim, gauges, kv_line, matrix, mcol, stats},
};
use eframe::egui::{self, Ui};
use flanager_proto::{PawnIoStats, Reading, RyzenStats};

fn limit_text(value: Option<f32>, limit: Option<f32>, unit: &str) -> Option<String> {
    let v = value?;
    Some(match limit {
        Some(l) => format!("{v:.1} / {l:.0} {unit}"),
        None => format!("{v:.1} {unit}"),
    })
}

/// A reading against its limit; the bar turns as the limit comes near.
fn limited<'a>(label: &'a str, reading: &Reading, unit: &str) -> Gauge<'a> {
    let t = tokens();
    let frac = reading
        .value
        .zip(reading.limit.filter(|l| *l > 0.0))
        .map(|(v, l)| v / l);
    Gauge {
        label,
        value: limit_text(reading.value, reading.limit, unit).unwrap_or(ufmt::MISSING.into()),
        frac,
        color: capacity_color(frac.unwrap_or(0.0) * 100.0, 90.0, 99.0, t.cpu),
    }
}

/// The columns of a table of cores that fit `width`, and how many such
/// tables fit side by side: two at most.
fn sides(width: f32, cols: &[crate::widgets::MatrixCol]) -> usize {
    let need: f32 = cols.iter().map(|c| c.width).sum();
    if width >= 2.0 * need + 16.0 { 2 } else { 1 }
}

pub(super) fn cpu(
    ui: &mut Ui,
    stats_: &RyzenStats,
    pawnio: Option<&PawnIoStats>,
    service: bool,
    height: &mut f32,
) {
    let t = tokens();
    ui.add_space(6.0);
    let source = if pawnio.is_some() {
        "Ryzen \u{b7} PawnIO"
    } else {
        "Ryzen"
    };
    block_title(
        ui,
        source,
        if service { "Local service" } else { "" },
        false,
    );
    if stats_.live_supported {
        super::live_section(ui, height, |ui| {
            // Firmware's own figure where it has one, else the energy
            // counters, which know no limit.
            let package = pawnio.and_then(|p| p.package_watts);
            let power = match (stats_.ppt_watts.value, package) {
                (None, Some(w)) => Gauge {
                    label: "Package power",
                    value: format!("{w:.1} W"),
                    frac: None,
                    color: t.cpu,
                },
                _ => limited("PPT", &stats_.ppt_watts, "W"),
            };
            let currents: Vec<String> = [&stats_.tdc_amps, &stats_.edc_amps]
                .into_iter()
                .map(|r| match (r.value, r.limit) {
                    (Some(v), Some(l)) => format!("{v:.0}/{l:.0}"),
                    (Some(v), None) => format!("{v:.0}"),
                    _ => ufmt::MISSING.into(),
                })
                .collect();
            let current = |r: &Reading| {
                r.value
                    .zip(r.limit.filter(|l| *l > 0.0))
                    .map(|(v, l)| v / l)
            };
            let busiest = current(&stats_.tdc_amps)
                .into_iter()
                .chain(current(&stats_.edc_amps))
                .reduce(f32::max);
            let any_current = stats_.tdc_amps.value.or(stats_.edc_amps.value).is_some();
            // The voltage now where the driver has it, else the average.
            let volts = pawnio
                .and_then(|p| p.core_voltage)
                .or(stats_.average_voltage)
                .map(|v| format!("{v:.3} V"));
            let fabric = stats_.fabric_mhz.map(|f| format!("{f:.0} MHz"));
            let rail: Vec<String> = volts.into_iter().chain(fabric).collect();
            let thermal = Reading {
                value: stats_.temperature_c,
                limit: stats_.thermal_limit_c,
            };
            let cols = if ui.available_width() >= 380.0 { 2 } else { 1 };
            gauges(
                ui,
                cols,
                &[
                    limited("Tctl / limit", &thermal, "°C"),
                    power,
                    Gauge {
                        label: "TDC / EDC",
                        value: if any_current {
                            format!("{} A", currents.join(" · "))
                        } else {
                            ufmt::MISSING.into()
                        },
                        frac: busiest,
                        color: capacity_color(busiest.unwrap_or(0.0) * 100.0, 90.0, 99.0, t.cpu),
                    },
                    Gauge {
                        label: "Vcore / FCLK",
                        value: if rail.is_empty() {
                            ufmt::MISSING.into()
                        } else {
                            rail.join(" · ")
                        },
                        frac: None,
                        color: t.cpu,
                    },
                ],
            );
            let mhz = |v: Option<f32>| ufmt::opt(v, |v| format!("{v:.0} MHz"));
            let watts = |v: Option<f32>| ufmt::opt(v, |v| format!("{v:.1} W"));
            let volt = |v: Option<f32>| ufmt::opt(v, |v| format!("{v:.3} V"));
            stats(
                ui,
                &[
                    ("PEAK CLOCK", mhz(stats_.peak_mhz), t.text),
                    ("CORE POWER", watts(stats_.core_watts), t.text),
                    ("SOC POWER", watts(stats_.soc_watts), t.text),
                ],
            );
            stats(
                ui,
                &[
                    ("PEAK VID", volt(stats_.peak_voltage), t.text),
                    ("AVG VID", volt(stats_.average_voltage), t.text),
                    ("SOC", volt(stats_.soc_voltage), t.text),
                ],
            );
        });
        if !stats_.cores.is_empty() {
            let cores = &stats_.cores;
            let power = pawnio.is_some_and(|p| p.core_watts.iter().any(Option::is_some));
            // A reading no core has gets no column; one that some cores
            // lack shows a dash for them.
            let all = [
                (mcol("CORE", 40.0, false), true),
                (
                    mcol("CLOCK", 50.0, true),
                    cores.iter().any(|c| c.current_mhz.is_some()),
                ),
                (
                    mcol("EFF", 50.0, true),
                    cores.iter().any(|c| c.effective_mhz.is_some()),
                ),
                (
                    mcol("C0", 46.0, true),
                    cores.iter().any(|c| c.active_pct.is_some()),
                ),
                (
                    mcol("°C", 40.0, true),
                    cores.iter().any(|c| c.temperature_c.is_some()),
                ),
                (mcol("W", 48.0, true), power),
            ];
            let (cols, kinds): (Vec<_>, Vec<usize>) = all
                .into_iter()
                .enumerate()
                .filter(|(_, (_, on))| *on)
                .map(|(i, (col, _))| (col, i))
                .unzip();
            block_title(
                ui,
                "Physical cores",
                "clocks in MHz · C0 time active",
                false,
            );
            let n = sides(ui.available_width(), &cols);
            matrix(ui, &cols, cores.len(), n, LINE, |p, i, k, cell| {
                let c = &cores[i];
                let mhz = |v: f32| format!("{v:.0}");
                let (text, color) = match kinds[k] {
                    0 => (i.to_string(), t.muted),
                    1 => (ufmt::opt(c.current_mhz, mhz), t.text2),
                    2 => (ufmt::opt(c.effective_mhz, mhz), t.text),
                    3 => (ufmt::opt(c.active_pct, ufmt::pct), t.text2),
                    4 => (ufmt::opt(c.temperature_c, |v| format!("{v:.0}")), t.text2),
                    _ => (
                        ufmt::opt(
                            pawnio.and_then(|p| p.core_watts.get(i).copied().flatten()),
                            |w| format!("{w:.2}"),
                        ),
                        t.text2,
                    ),
                };
                cell_text(p, cell, cols[k].right, &text, color);
            });
        }
    } else {
        ui.add(
            egui::Label::new(dim(
                "This CPU reports hardware details only. Live Ryzen readings are unavailable.",
            ))
            .wrap(),
        );
    }
    let info = &stats_.info;
    if !info.socket.is_empty() {
        kv_line(ui, KEY_W, "Package", &info.socket);
    }
    if !info.chipset.is_empty() {
        kv_line(ui, KEY_W, "Chipset", &info.chipset);
    }
    if let (Some(f), Some(m), Some(s)) = (info.family, info.model, info.stepping) {
        kv_line(
            ui,
            KEY_W,
            "Family / model / step",
            &format!("{f} / {m} / {s}"),
        );
    }
    let cache: Vec<String> = ["L1d", "L1i", "L2", "L3"]
        .into_iter()
        .zip(info.cache_kib)
        .filter_map(|(name, kib)| {
            Some(format!(
                "{name} {}",
                ufmt::cap_short(u64::from(kib?) * 1024)
            ))
        })
        .collect();
    if !cache.is_empty() {
        kv_line(ui, KEY_W, "Cache", &cache.join(" · "))
            .on_hover_text("L1 and L2 for each core, L3 shared");
    }
}

pub(super) fn linux(
    ui: &mut Ui,
    stats_: &flanager_proto::LinuxCpu,
    service: bool,
    height: &mut f32,
) {
    let t = tokens();
    ui.add_space(6.0);
    block_title(
        ui,
        "Linux CPU sensors",
        if service { "Local service" } else { "" },
        false,
    );
    super::live_section(ui, height, |ui| {
        let watts = |v: Option<f32>| ufmt::opt(v, |v| format!("{v:.1} W"));
        let volt = |v: Option<f32>| ufmt::opt(v, |v| format!("{v:.3} V"));
        stats(
            ui,
            &[
                ("PACKAGE", watts(stats_.package_watts), t.text),
                ("CORE", watts(stats_.core_watts), t.text),
                ("SOC", watts(stats_.soc_watts), t.text),
                ("VCORE", volt(stats_.core_voltage), t.text),
                ("VSOC", volt(stats_.soc_voltage), t.text),
            ],
        );
    });
    if stats_.cores.is_empty() {
        return;
    }
    let cores = &stats_.cores;
    let multiple = cores.iter().any(|c| c.package != cores[0].package);
    let all = [
        (mcol("CORE", 56.0, false), true),
        (
            mcol("CLOCK", 56.0, true),
            cores.iter().any(|c| c.current_mhz.is_some()),
        ),
        (
            mcol("°C", 44.0, true),
            cores.iter().any(|c| c.temperature_c.is_some()),
        ),
    ];
    let (cols, kinds): (Vec<_>, Vec<usize>) = all
        .into_iter()
        .enumerate()
        .filter(|(_, (_, on))| *on)
        .map(|(i, (col, _))| (col, i))
        .unzip();
    block_title(ui, "Physical cores", "clocks in MHz", false).on_hover_text(
        "CPUFreq scaling clock for one thread of each physical core. May reflect the \
         requested frequency.",
    );
    let n = sides(ui.available_width(), &cols);
    matrix(ui, &cols, cores.len(), n, LINE, |p, i, k, cell| {
        let c = &cores[i];
        let (text, color) = match kinds[k] {
            0 if multiple => (format!("{} / {}", c.package, c.core), t.muted),
            0 => (c.core.to_string(), t.muted),
            1 => (ufmt::opt(c.current_mhz, |v| format!("{v:.0}")), t.text),
            _ => (ufmt::opt(c.temperature_c, |v| format!("{v:.0}")), t.text2),
        };
        cell_text(p, cell, cols[k].right, &text, color);
    });
}

/// Speed, timings and voltage of the memory, where the platform tells.
pub(super) fn memory(ui: &mut Ui, stats: &RyzenStats) {
    let info = &stats.info;
    if let Some(mhz) = info.memory_mhz {
        kv_line(ui, KEY_W, "Speed", &format!("{mhz} MHz"));
    }
    if let Some([cl, rcd, rp, ras]) = info.timings {
        kv_line(ui, KEY_W, "Timings", &format!("{cl}-{rcd}-{rp}-{ras}"))
            .on_hover_text("CL - tRCDRD - tRP - tRAS");
    }
    if let Some(mv) = info.memory_mv {
        kv_line(
            ui,
            KEY_W,
            "DRAM VDDIO",
            &format!("{:.3} V", f32::from(mv) / 1000.0),
        );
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
                            memory(ui, data);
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
