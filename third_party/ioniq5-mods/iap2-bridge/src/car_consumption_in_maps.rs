// What Google Maps and Apple Maps make of the car's consumption, worked out from the finished messages.

use super::*;

fn ioniq5() -> EvProfile {
    EvProfile::from_params(Some(72.6), None, "metric", false).ioniq5()
}

fn telemetry(car_wh_per_km: Option<u32>, outside_c: f32) -> EvTelemetry {
    EvTelemetry {
        soc_pct: Some(100.0),
        outside_temp_c: Some(outside_c),
        car_wh_per_km,
        ..Default::default()
    }
}

/// The value of a line through points at this place, held outside of them
fn on_line(points: &[(f64, f64)], x: f64) -> f64 {
    let (first, last) = (points[0], points[points.len() - 1]);
    let x = x.clamp(first.0, last.0);
    let pair = points.windows(2).find(|pair| x <= pair[1].0).unwrap();
    let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
    y0 + (y1 - y0) * (x - x0) / (x1 - x0)
}

/// The parts of the message that decide the consumption
struct Model {
    road_load: [f64; 3],
    /// Per speed in m/s: loss over wheel power, in W
    drivetrain: Vec<(f64, Vec<(f64, f64)>)>,
    pack_loss: Vec<(f64, f64)>,
    /// Power now and later, seconds to W
    aux: Vec<(f64, f64)>,
}

fn bytes<'a>(value: &PbVal<'a>) -> &'a [u8] {
    match value {
        PbVal::Bytes(b) => b,
        _ => panic!("expected a submessage"),
    }
}

fn number(value: &PbVal<'_>) -> f64 {
    match value {
        PbVal::Varint(n) => ((n >> 1) as i64 ^ -((n & 1) as i64)) as f64,
        PbVal::Fixed32(b) => f64::from(f32::from_le_bytes(*b)),
        PbVal::Bytes(b) => unwrap_u64(b) as f64,
    }
}

fn point(message: &[u8]) -> (f64, f64) {
    let fields = decode_pb_fields(message);
    (number(&fields[0].1), number(&fields[1].1))
}

impl Model {
    fn read(message: &[u8], outside_c: f32) -> Self {
        let top = decode_pb_fields(message);
        let field = |id| top.iter().filter(move |(f, _)| *f == id).map(|(_, v)| bytes(v));
        let road: Vec<f64> = decode_pb_fields(field(2).next().unwrap())
            .iter()
            .map(|(_, v)| f64::from(unwrap_f32(bytes(v))))
            .collect();
        let drivetrain = decode_pb_fields(field(3).next().unwrap())
            .iter()
            .map(|(_, row)| {
                let row = decode_pb_fields(bytes(row));
                (number(&row[0].1), row[1..].iter().map(|(_, p)| point(bytes(p))).collect())
            })
            .collect();
        let pack_loss = decode_pb_fields(field(5).next().unwrap()).iter().map(|(_, p)| point(bytes(p))).collect();
        let mut aux: Vec<(f64, f64)> = field(6)
            .map(|p| {
                let fields = decode_pb_fields(p);
                let PbVal::Varint(seconds) = fields[0].1 else { panic!("6.1 must be a varint") };
                (seconds as f64, number(&fields[1].1))
            })
            .collect();
        let last = aux.last().map_or(-900.0, |p| p.0);
        aux.push((last + 900.0, f64::from(aux_curve_w(outside_c))));
        aux.push((1e9, f64::from(aux_curve_w(outside_c))));
        Self { road_load: [road[0], road[1], road[2]], drivetrain, pack_loss, aux }
    }

    /// Wh/km at a steady speed on a slope, so many seconds from now
    fn wh_per_km(&self, kmh: f64, slope: f64, seconds: f64) -> f64 {
        let speed = kmh / 3.6;
        let [a, b, c] = self.road_load;
        let wheel = (a + b * speed + c * speed * speed + 2_050.0 * 9.81 * slope) * speed;
        let losses: Vec<(f64, f64)> = self.drivetrain.iter().map(|(s, row)| (*s, on_line(row, wheel))).collect();
        let battery = wheel + on_line(&losses, speed) + on_line(&self.aux, seconds);
        (battery + on_line(&self.pack_loss, battery)) / kmh
    }
}

fn google(tel: &EvTelemetry) -> Model {
    let message = encode_aa_energy_model_live(&ioniq5(), 68_200, 68_200, Some(tel));
    assert!(message.len() < 3_000, "libcpaac.so takes 4096 bytes: {}", message.len());
    Model::read(&message, tel.outside_temp_c.unwrap())
}

#[test]
fn google_maps_never_promises_more_than_the_car_on_a_flat_road() {
    for outside_c in [-10.0, 0.0, 5.0, 10.0, 20.0, 30.0] {
        for car in [150, 170, 210, 270, 400] {
            let model = google(&telemetry(Some(car), outside_c));
            let today = google(&telemetry(None, outside_c));
            for kmh in 20..=140 {
                let kmh = f64::from(kmh);
                let got = model.wh_per_km(kmh, 0.0, 0.0);
                let want = f64::from(car).max(today.wh_per_km(kmh, 0.0, 0.0));
                assert!(got > want * 0.99, "{car} Wh/km, {outside_c} C, {kmh} km/h: {got} < {want}");
                assert!(got < want * 1.05, "{car} Wh/km, {outside_c} C, {kmh} km/h: {got} > {want}");
            }
        }
    }
}

#[test]
fn heating_at_the_start_does_not_hide_the_shortfall() {
    let tel = EvTelemetry { aux_w: Some(4_000), battery_heater_w: 5_000, ..telemetry(Some(210), 5.0) };
    let model = google(&tel);
    for minutes in [0.0, 15.0, 30.0, 45.0, 90.0] {
        for kmh in [50.0, 80.0, 100.0] {
            let got = model.wh_per_km(kmh, 0.0, minutes * 60.0);
            assert!(got > 207.9, "{kmh} km/h after {minutes} min: {got}");
        }
    }
    let off = google(&EvTelemetry { aux_w: Some(300), ..telemetry(Some(210), 5.0) });
    assert!(off.wh_per_km(50.0, 0.0, 0.0) > 207.9, "climate off");
}

#[test]
fn hills_keep_the_whole_correction() {
    let model = google(&telemetry(Some(210), 5.0));
    for kmh in [50.0, 80.0] {
        let up_and_down = (model.wh_per_km(kmh, 0.03, 0.0) + model.wh_per_km(kmh, -0.03, 0.0)) / 2.0;
        assert!(up_and_down > 207.9, "{kmh} km/h: {up_and_down}");
    }
}

#[test]
fn without_a_value_google_maps_gets_the_five_rows_as_before() {
    assert_eq!(google(&telemetry(None, 5.0)).drivetrain.len(), 5);
    assert_eq!(google(&telemetry(Some(210), 5.0)).drivetrain.len(), 17);
}

fn apple(tel: &EvTelemetry) -> serde_json::Value {
    let models = EvModels::for_profile(&ioniq5());
    models.set_consumption(tel);
    let bytes = models.consumption_bytes();
    let (end, text) = bytes.split_last().unwrap();
    assert_eq!(*end, 0);
    serde_json::from_slice::<serde_json::Value>(text).unwrap()["vehicle_parameters"].clone()
}

fn apple_values(model: &serde_json::Value) -> Vec<f64> {
    let values = model["vehicle_consumption_values_wh_per_m"].as_array().unwrap();
    values.iter().map(|v| v.as_f64().unwrap()).collect()
}

#[test]
fn apple_maps_gets_at_least_the_car_at_every_value() {
    // 20 C gives 400 W, for which the model is a fixed text
    for outside_c in [5.0, 20.0] {
        let before = apple_values(&apple(&telemetry(None, outside_c)));
        let raised = apple_values(&apple(&telemetry(Some(210), outside_c)));
        assert_eq!(raised.len(), 10);
        for (new, old) in raised.iter().zip(before) {
            assert!((new - old.max(0.21)).abs() < 1e-9, "{outside_c} C: {old} became {new}");
        }
    }
}

#[test]
fn apple_maps_does_not_count_the_heating_twice() {
    let heating = |car| EvTelemetry { aux_w: Some(4_000), battery_heater_w: 5_000, ..telemetry(car, 5.0) };
    let power = |tel: &EvTelemetry| apple(tel)["vehicle_auxiliary_power_w"].as_f64().unwrap();
    assert_eq!(power(&heating(None)), 9_000.0);
    assert_eq!(power(&heating(Some(210))), 900.0);
    let off = EvTelemetry { aux_w: Some(300), ..telemetry(Some(210), 5.0) };
    assert_eq!(power(&off), 300.0);
}

const CHARGE_80: [u8; 8] = [0, 0, 15, 0, 0, 0, 0, 160];

fn computer(km: u16) -> [u8; 2] {
    km.to_le_bytes()
}

/// `0x226` with 5 C outside, km as the unit and this range on the cluster
fn cluster(km: u16) -> [u8; 6] {
    let [low, high] = km.to_le_bytes();
    [0, 0, 0, 45, low, high | 0x10]
}

#[test]
fn live_frames_give_the_charge_and_both_ranges() {
    let mut tel = EvTelemetry { soc_pct: Some(60.0), ..Default::default() };
    assert_eq!(tel.live, Live::default(), "a charge from a file is not live");
    assert!(tel.apply_can_frame(false, false, 0x2FC, &CHARGE_80));
    assert!(tel.apply_can_frame(false, false, 0x2B7, &computer(264)));
    assert!(tel.apply_can_frame(false, false, 0x226, &cluster(250)));
    let live = Live { charge_pct: Some(80.0), computer_km: Some(264), cluster_km: Some(250) };
    assert_eq!(tel.live, live);
    assert!(!tel.apply_can_frame(false, false, 0x2B7, &computer(0)), "0 km is no range");
    assert_eq!(tel.live, live);
    let status = status_value(&ioniq5(), &tel, None, None);
    assert_eq!(status["range"], serde_json::json!(250), "Maps gets the lower range too");

    assert!(tel.forget_live_climate());
    assert_eq!(tel.live, Live::default(), "both have to come again after the car slept");
    assert_eq!(tel.soc_pct, Some(80.0));
}

#[test]
fn miles_become_kilometres() {
    let mut tel = EvTelemetry::default();
    assert!(tel.apply_can_frame(false, true, 0x2B7, &computer(200)));
    assert!(tel.apply_can_frame(false, true, 0x226, &cluster(190)));
    assert_eq!((tel.live.computer_km, tel.live.cluster_km), (Some(322), Some(306)));
}

#[test]
fn a_reading_needs_a_car_that_is_not_charging() {
    let mut tel = EvTelemetry {
        live: Live { charge_pct: Some(80.0), computer_km: Some(264), cluster_km: None },
        ..Default::default()
    };
    let start = Instant::now();
    let later = start + Duration::from_secs(10);
    let mut car = CarConsumption::default();
    assert!(!tel.follow_consumption(&ioniq5(), &mut car, start));
    tel.charging = Some(true);
    assert!(!tel.follow_consumption(&ioniq5(), &mut car, later));
    tel.charging = Some(false);
    assert!(!tel.follow_consumption(&ioniq5(), &mut car, later));
    assert!(tel.follow_consumption(&ioniq5(), &mut car, later + Duration::from_secs(10)));
    assert_eq!(tel.car_wh_per_km, Some(210));
}

#[test]
fn a_start_at_a_low_charge_uses_the_value_of_the_last_drive() {
    let dir = std::env::temp_dir().join(format!("ev-consumption-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let soc_file = dir.join("ev-soc").to_str().unwrap().to_string();
    std::fs::write(dir.join("ev-consumption"), "0.30303\n").unwrap();
    let start = || EvTelemetry { soc_pct: Some(8.0), ..Default::default() };
    let tel = start().with_saved_consumption(&ioniq5(), &soc_file);
    assert_eq!(tel.car_wh_per_km, Some(210));
    // 8 % of 68.2 kWh, and no range from the car yet
    assert_eq!(status_value(&ioniq5(), &tel, None, None)["range"], serde_json::json!(25));
    assert_eq!(status_value(&ioniq5(), &start(), None, None)["range"], serde_json::json!(30));
    let snapshot = build_aa_ev_snapshot_bytes(&ioniq5(), &tel, None, None, 1);
    assert_eq!(u16::from_le_bytes([snapshot[12], snapshot[13]]), 25);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(consumption_file(""), None);
    assert_eq!(start().with_saved_consumption(&ioniq5(), "").car_wh_per_km, None);
}
