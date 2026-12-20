//! Vermeer single-CCD PM table. Field indices follow ryzen_monitor's
//! pm_table_0x380905 and ZenStates-Core's PowerTable. Read only through C0.
use flanager_proto::{Reading, RyzenStats};

pub(super) const VERSION: u64 = 0x380905;
pub(super) const FIELDS: usize = 236;
pub(super) type Table = [f32; FIELDS];

fn valid(v: f32, min: f32, max: f32) -> Option<f32> {
    (min..=max).contains(&v).then_some(v)
}

pub(super) fn apply(t: &Table, stats: &mut RyzenStats) {
    // Reject blank, corrupt or incompatible tables as a unit.
    let Some(limit) = valid(t[4], 40., 125.) else {
        return;
    };
    if valid(t[0], 5., 1000.).is_none() || valid(t[5], 1., 125.).is_none() {
        return;
    }
    let reading = |i: usize| Reading {
        limit: valid(t[i], 1., 1000.),
        value: valid(t[i + 1], 0., 1000.),
    };
    stats.ppt_watts = reading(0);
    stats.tdc_amps = reading(2);
    stats.thermal_limit_c = Some(limit);
    stats.edc_amps = reading(8);
    stats.soc_watts = valid(t[25], 0.01, 200.);
    stats.soc_voltage = valid(t[45], 0.1, 2.).or(stats.soc_voltage);
    stats.fabric_mhz = valid(t[48], 100., 4000.);
    if let Some(mhz) = valid(t[51], 400., 3200.) {
        stats.info.memory_mhz = Some(mhz.round() as u16);
    }
    stats.peak_voltage = valid(t[141], 0.1, 2.);
    // A six-core part can have fused-off slots anywhere within this
    // eight-lane table. Do not silently misattribute temperatures.
    if stats.cores.len() != 8 || t[212..220].iter().any(|&v| valid(v, 0.1, 8.).is_none()) {
        return;
    }
    // Mean across physical cores for this sample, not a time average.
    let volts = &t[180..188];
    if volts.iter().all(|&v| valid(v, 0.1, 2.).is_some()) {
        stats.average_voltage = Some(volts.iter().sum::<f32>() / 8.);
    }
    for (i, core) in stats.cores.iter_mut().enumerate() {
        core.temperature_c = valid(t[188 + i], 1., 125.);
        core.current_mhz = Some(t[212 + i] * 1000.);
        core.effective_mhz = valid(t[220 + i], 0., 8.).map(|v| v * 1000.);
        core.active_pct = valid(t[228 + i], 0., 100.01).map(|v| v.min(100.));
    }
    stats.peak_mhz = stats
        .cores
        .iter()
        .filter_map(|c| c.effective_mhz)
        .reduce(f32::max);
}

#[cfg(test)]
mod tests {
    use super::*;
    use flanager_proto::RyzenCore;

    #[test]
    fn full_table_units_and_lanes() {
        let mut t = [0.; FIELDS];
        t[..10].copy_from_slice(&[142., 66., 95., 33., 90., 74., 0., 0., 140., 70.]);
        t[48] = 1800.;
        t[180..188].fill(1.25);
        t[212..220].fill(4.25);
        t[195] = 56.;
        t[227] = 2.5;
        t[235] = 59.;
        let mut stats = RyzenStats {
            cores: vec![RyzenCore::default(); 8],
            ..Default::default()
        };
        apply(&t, &mut stats);
        assert_eq!(stats.peak_mhz, Some(2500.));
        assert_eq!(stats.cores[7].temperature_c, Some(56.));
        assert_eq!(stats.cores[7].current_mhz, Some(4250.));
        assert_eq!(stats.cores[7].active_pct, Some(59.));
        assert_eq!(stats.ppt_watts.limit, Some(142.));
        assert_eq!(stats.tdc_amps.value, Some(33.));
        assert_eq!(stats.edc_amps.limit, Some(140.));
        assert_eq!(stats.average_voltage, Some(1.25));
    }

    #[test]
    fn bad_or_partial_table_does_not_invent_per_core_data() {
        let mut t = [f32::NAN; FIELDS];
        let mut stats = RyzenStats {
            cores: vec![RyzenCore::default(); 6],
            ..Default::default()
        };
        apply(&t, &mut stats);
        assert_eq!(stats.ppt_watts, Reading::default());
        t[0] = 142.;
        t[4] = 90.;
        t[5] = 58.;
        t[212..220].fill(4.25);
        t[188] = 50.;
        apply(&t, &mut stats);
        assert_eq!(stats.cores[0], RyzenCore::default());
        assert_eq!(stats.thermal_limit_c, Some(90.));
        assert_eq!(stats.fabric_mhz, None);
    }
}
