//! The consumption the car itself counts with, for the range in Google Maps and Apple Maps.
//!
//! The car shows a range that follows from how it was driven. Charge and range together give its
//! consumption. Maps gets the higher of that and the model of `ev.rs`, so on a flat road it does not
//! promise more range than the car. Everything here returns `None` instead of failing: then Maps gets
//! the model alone.

use std::time::{Duration, Instant};

/// Below this the car's consumption is a wrong reading, in Wh/km.
const LOWEST_WH_PER_KM: f64 = 100.0;
/// A higher one counts as this much. To ignore it would leave Maps with an older, lower value.
const HIGHEST_WH_PER_KM: f64 = 400.0;
/// What the file may hold: the limits above for batteries of 32 to 100 kWh.
const PCT_PER_KM: std::ops::RangeInclusive<f64> = 0.1..=1.3;
/// Below this charge, whole kilometres and half percents are too coarse.
const LOWEST_CHARGE_PCT: f64 = 5.0;
/// Maps may plan a new route when the consumption changes, so it moves in steps of this many Wh/km.
const STEP_WH_PER_KM: f64 = 5.0;
/// A value that differs more than this from the last one has to last for `SETTLE`: after charging, the
/// new charge can arrive before the new range.
const JUMP: f64 = 0.10;
const SETTLE: Duration = Duration::from_secs(10);

/// What the car said last. Only live values: none from a file, and none from before the car slept.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Live {
    pub charge_pct: Option<f64>,
    /// Range of the drive computer
    pub computer_km: Option<u16>,
    /// Range of the instrument cluster
    pub cluster_km: Option<u16>,
}

impl Live {
    /// The lower of the two ranges. A cluster range of less than half the other is a frame that was
    /// not filled completely.
    pub fn range_km(&self) -> Option<u16> {
        match (self.computer_km, self.cluster_km) {
            (Some(computer), Some(cluster)) if cluster >= computer / 2 => Some(computer.min(cluster)),
            (Some(computer), _) => Some(computer),
            (None, cluster) => cluster,
        }
    }

    /// The car's consumption in battery percent per km. In percent it stays right when the battery
    /// size changes, by a new health reading or a learned size.
    pub fn pct_per_km(&self, capacity_wh: u32) -> Option<f64> {
        let charge = self.charge_pct.filter(|&pct| pct >= LOWEST_CHARGE_PCT)?;
        let range = self.range_km().filter(|&km| km > 0)?;
        let pct_per_km = charge / f64::from(range);
        let wh_per_pct = f64::from(capacity_wh) / 100.0;
        (pct_per_km * wh_per_pct >= LOWEST_WH_PER_KM).then(|| pct_per_km.min(HIGHEST_WH_PER_KM / wh_per_pct))
    }
}

/// The car's consumption as Maps gets it: the last good value, also after a restart.
#[derive(Debug, Default)]
pub struct CarConsumption {
    pct_per_km: Option<f64>,
    /// A value that jumped, and since when it is there
    waiting: Option<(f64, Instant)>,
    wh_per_km: Option<u32>,
}

impl CarConsumption {
    /// The value of the last drive. A missing or damaged file is no value.
    pub fn load(path: Option<&str>) -> Self {
        let pct_per_km = path
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| text.trim().parse().ok())
            .filter(|pct| PCT_PER_KM.contains(pct));
        Self { pct_per_km, ..Self::default() }
    }

    /// Keep the value for the next start. Returns whether it is in the file.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn save(&self, path: Option<&str>) -> bool {
        let (Some(pct), Some(path)) = (self.pct_per_km, path) else {
            return false;
        };
        let new = format!("{path}.new");
        std::fs::write(&new, format!("{pct:.5}\n")).and_then(|()| std::fs::rename(&new, path)).is_ok()
    }

    pub fn wh_per_km(&self) -> Option<u32> {
        self.wh_per_km
    }

    /// Take in what the car says now. Returns whether the value for Maps changed.
    pub fn follow(&mut self, reading: Option<f64>, capacity_wh: u32, now: Instant) -> bool {
        self.pct_per_km = self.accepted(reading, now).or(self.pct_per_km);
        let before = self.wh_per_km;
        self.wh_per_km = self.pct_per_km.map(|pct| step(pct * f64::from(capacity_wh) / 100.0, before));
        self.wh_per_km != before
    }

    fn accepted(&mut self, reading: Option<f64>, now: Instant) -> Option<f64> {
        let near = |old: f64, new: f64| (new - old).abs() <= old * JUMP;
        let waiting = self.waiting.take();
        let new = reading?;
        if self.pct_per_km.is_some_and(|old| near(old, new)) {
            return Some(new);
        }
        let since = waiting.filter(|&(old, _)| near(old, new)).map_or(now, |(_, since)| since);
        if now.saturating_duration_since(since) >= SETTLE {
            return Some(new);
        }
        self.waiting = Some((new, since));
        None
    }
}

/// The next full step up. A step holds until the car is a full step below it, so a value on the edge of
/// two steps does not change it all the time.
fn step(wh_per_km: f64, before: Option<u32>) -> u32 {
    let up = ((wh_per_km / STEP_WH_PER_KM).ceil() * STEP_WH_PER_KM).min(HIGHEST_WH_PER_KM);
    match before.map(f64::from) {
        Some(before) if up <= before && wh_per_km > before - 2.0 * STEP_WH_PER_KM => before as u32,
        _ => up as u32,
    }
}

/// The model that Google Maps gets, for a flat road at a steady speed.
pub struct Formula {
    /// A, B, C in N, N*s/m, N*s^2/m^2
    pub road_load: (f32, f32, f32),
    /// From the speed in m/s and the power at the wheels in W
    pub drivetrain_loss_w: fn(f64, f64) -> f64,
    pub pack_ohm: f64,
    pub pack_v: f64,
    pub aux_w: u32,
}

impl Formula {
    /// The power in W that the model lacks at this speed for the car's consumption, or 0.
    pub fn shortfall_w(&self, wh_per_km: u32, speed_ms: f64) -> f64 {
        let (a, b, c) = self.road_load;
        let force = f64::from(a) + f64::from(b) * speed_ms + f64::from(c) * speed_ms * speed_ms;
        let wheel = force * speed_ms;
        let battery = wheel + (self.drivetrain_loss_w)(speed_ms, wheel) + f64::from(self.aux_w);
        let amps = battery / self.pack_v;
        let car = f64::from(wh_per_km) * 3.6 * speed_ms;
        (car - battery - self.pack_ohm * amps * amps).max(0.0)
    }
}

/// The consumption model for Apple Maps with each of its values raised to the car's.
pub fn raise_values(model: &str, wh_per_km: u32) -> Option<String> {
    let (head, rest) = model.split_once("\"vehicle_consumption_values_wh_per_m\":[")?;
    let (values, tail) = rest.split_once(']')?;
    let car = f64::from(wh_per_km) / 1000.0;
    let raised: Result<Vec<String>, std::num::ParseFloatError> =
        values.split(',').map(|value| Ok(value.trim().parse::<f64>()?.max(car).to_string())).collect();
    let raised = raised.ok()?.join(",");
    Some(format!("{head}\"vehicle_consumption_values_wh_per_m\":[{raised}]{tail}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAPACITY_WH: u32 = 68_200;

    fn live(charge: f64, computer: u16, cluster: u16) -> Live {
        let known = |km: u16| (km > 0).then_some(km);
        Live { charge_pct: Some(charge), computer_km: known(computer), cluster_km: known(cluster) }
    }

    fn wh_per_km(live: Live) -> Option<f64> {
        live.pct_per_km(CAPACITY_WH).map(|pct| pct * f64::from(CAPACITY_WH) / 100.0)
    }

    #[test]
    fn consumption_is_the_energy_left_over_the_range() {
        let got = wh_per_km(live(80.0, 264, 0)).unwrap();
        assert!((got - 206.67).abs() < 0.01, "{got}");
    }

    #[test]
    fn the_lower_of_the_two_ranges_counts() {
        assert_eq!(live(80.0, 264, 250).range_km(), Some(250));
        assert_eq!(live(80.0, 250, 264).range_km(), Some(250));
        assert_eq!(live(80.0, 264, 0).range_km(), Some(264));
        assert_eq!(live(80.0, 0, 264).range_km(), Some(264));
        assert_eq!(live(80.0, 0, 0).range_km(), None);
    }

    #[test]
    fn a_cluster_range_below_half_of_the_other_is_a_wrong_reading() {
        assert_eq!(live(80.0, 264, 132).range_km(), Some(132));
        assert_eq!(live(80.0, 264, 131).range_km(), Some(264));
    }

    #[test]
    fn no_consumption_without_both_values_or_at_a_very_low_charge() {
        assert_eq!(Live::default().pct_per_km(CAPACITY_WH), None);
        assert_eq!(live(80.0, 0, 0).pct_per_km(CAPACITY_WH), None);
        assert_eq!(Live { charge_pct: None, ..live(80.0, 264, 0) }.pct_per_km(CAPACITY_WH), None);
        assert_eq!(live(4.5, 15, 0).pct_per_km(CAPACITY_WH), None);
        assert!(live(5.0, 16, 0).pct_per_km(CAPACITY_WH).is_some());
        assert_eq!(live(f64::NAN, 264, 0).pct_per_km(CAPACITY_WH), None);
    }

    #[test]
    fn too_low_is_ignored_and_too_high_is_capped() {
        assert_eq!(live(80.0, 546, 0).pct_per_km(CAPACITY_WH), None);
        assert!(live(80.0, 545, 0).pct_per_km(CAPACITY_WH).is_some());
        let capped = wh_per_km(live(80.0, 50, 0)).unwrap();
        assert!((capped - 400.0).abs() < 1e-9, "{capped}");
        assert_eq!(live(80.0, 264, 0).pct_per_km(0), None);
    }

    /// A value of so many Wh/km, as `Live` would give it
    fn reading(wh_per_km: f64) -> Option<f64> {
        Some(wh_per_km / f64::from(CAPACITY_WH) * 100.0)
    }

    fn settled(wh_per_km: f64, start: Instant) -> CarConsumption {
        let mut car = CarConsumption::default();
        car.follow(reading(wh_per_km), CAPACITY_WH, start);
        car.follow(reading(wh_per_km), CAPACITY_WH, start + SETTLE);
        car
    }

    #[test]
    fn the_first_value_counts_after_ten_steady_seconds() {
        let start = Instant::now();
        let mut car = CarConsumption::default();
        assert!(!car.follow(reading(207.0), CAPACITY_WH, start));
        assert!(!car.follow(reading(208.0), CAPACITY_WH, start + Duration::from_secs(9)));
        assert_eq!(car.wh_per_km(), None);
        assert!(car.follow(reading(207.0), CAPACITY_WH, start + SETTLE));
        assert_eq!(car.wh_per_km(), Some(210));
    }

    #[test]
    fn a_jump_has_to_last_but_a_small_change_counts_at_once() {
        let start = Instant::now();
        let mut car = settled(207.0, start);
        let at = |s| start + SETTLE + Duration::from_secs(s);
        assert!(car.follow(reading(214.0), CAPACITY_WH, at(1)));
        assert_eq!(car.wh_per_km(), Some(215));
        // The new charge after charging, with the range from before it
        assert!(!car.follow(reading(307.0), CAPACITY_WH, at(2)));
        assert!(!car.follow(reading(212.0), CAPACITY_WH, at(4)));
        // The wait starts again with each jump
        assert!(!car.follow(reading(260.0), CAPACITY_WH, at(5)));
        assert!(!car.follow(reading(155.0), CAPACITY_WH, at(10)));
        assert!(!car.follow(reading(260.0), CAPACITY_WH, at(16)));
        assert!(!car.follow(None, CAPACITY_WH, at(17)));
        assert!(!car.follow(reading(260.0), CAPACITY_WH, at(27)));
        assert!(car.follow(reading(260.0), CAPACITY_WH, at(37)));
        assert_eq!(car.wh_per_km(), Some(260));
    }

    #[test]
    fn it_rises_at_once_and_falls_only_a_full_step_below() {
        let start = Instant::now();
        let mut car = settled(204.9, start);
        assert_eq!(car.wh_per_km(), Some(205));
        assert!(car.follow(reading(205.1), CAPACITY_WH, start));
        assert_eq!(car.wh_per_km(), Some(210));
        assert!(!car.follow(reading(204.9), CAPACITY_WH, start));
        assert!(!car.follow(reading(200.1), CAPACITY_WH, start));
        assert!(car.follow(reading(199.9), CAPACITY_WH, start));
        assert_eq!(car.wh_per_km(), Some(200));
    }

    #[test]
    fn the_last_value_stays_without_a_new_one_and_follows_the_battery_size() {
        let start = Instant::now();
        let mut car = settled(207.0, start);
        assert!(!car.follow(None, CAPACITY_WH, start + Duration::from_secs(9_000)));
        assert_eq!(car.wh_per_km(), Some(210));
        // 207 of 68.2 kWh is the same range as 220.4 of 72.6 kWh
        assert!(car.follow(None, 72_600, start));
        assert_eq!(car.wh_per_km(), Some(225));
        assert!(car.follow(None, u32::MAX, start));
        assert_eq!(car.wh_per_km(), Some(400));
    }

    #[test]
    fn the_file_keeps_the_value_for_the_next_start() {
        let dir = std::env::temp_dir().join(format!("car-consumption-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("value");
        let path = file.to_str();
        let now = Instant::now();
        assert!(settled(207.0, now).save(path));
        let mut car = CarConsumption::load(path);
        assert_eq!(car.wh_per_km(), None);
        assert!(car.follow(None, CAPACITY_WH, now));
        assert_eq!(car.wh_per_km(), Some(210));

        assert!(!CarConsumption::default().save(path));
        assert!(CarConsumption::load(path).pct_per_km.is_some(), "nothing known keeps the file");
        for damaged in ["", "x", "NaN", "inf", "-0.3", "0.09", "1.31"] {
            std::fs::write(&file, damaged).unwrap();
            assert_eq!(CarConsumption::load(path).pct_per_km, None, "{damaged:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!settled(207.0, now).save(path), "the folder is gone");
        assert_eq!(CarConsumption::load(path).pct_per_km, None);
        assert!(!settled(207.0, now).save(None));
        assert_eq!(CarConsumption::load(None).pct_per_km, None);
    }

    fn formula() -> Formula {
        Formula {
            road_load: (210.0, 1.75, 0.452),
            drivetrain_loss_w: |speed, wheel| wheel * 0.08 + speed * 8.0,
            pack_ohm: 0.055,
            pack_v: 697.0,
            aux_w: 925,
        }
    }

    #[test]
    fn the_shortfall_lifts_the_formula_to_the_car() {
        // 80 km/h: the formula gives 155.6 Wh/km, so 54.4 Wh/km are missing for 210
        let got = formula().shortfall_w(210, 80.0 / 3.6);
        assert!((got - 54.4 * 80.0).abs() < 40.0, "{got}");
        assert_eq!(formula().shortfall_w(210, 0.0), 0.0);
        assert_eq!(formula().shortfall_w(210, 130.0 / 3.6), 0.0, "fast driving already costs more");
    }

    #[test]
    fn more_heating_leaves_a_smaller_shortfall() {
        let at = |aux_w| Formula { aux_w, ..formula() }.shortfall_w(210, 20.0);
        let difference = at(500) - at(925);
        assert!((425.0..430.0).contains(&difference), "425 W and its loss in the battery: {difference}");
    }

    #[test]
    fn the_loss_inside_the_battery_is_part_of_the_formula() {
        let at = |pack_ohm| Formula { pack_ohm, ..formula() }.shortfall_w(400, 100.0 / 3.6);
        // 100 km/h takes 19.4 kW, so 27.8 A and 77 W in 0.1 ohm
        let loss = at(0.0) - at(0.1);
        assert!((loss - 77.0).abs() < 2.0, "{loss}");
    }

    #[test]
    fn apple_values_are_raised_to_the_car() {
        let model = r#"{"a":400.0,"vehicle_consumption_values_wh_per_m":[0.1823,0.2066,0.2584],"b":6.42}"#;
        assert_eq!(
            raise_values(model, 210).as_deref(),
            Some(r#"{"a":400.0,"vehicle_consumption_values_wh_per_m":[0.21,0.21,0.2584],"b":6.42}"#)
        );
        for broken in ["{}", r#"{"vehicle_consumption_values_wh_per_m":[0.1"#, r#"{"vehicle_consumption_values_wh_per_m":[x]}"#] {
            assert_eq!(raise_values(broken, 210), None, "{broken}");
        }
    }
}
