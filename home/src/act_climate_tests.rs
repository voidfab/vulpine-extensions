use super::*;

fn raw(json: &str) -> Value {
    py::loads_bytes(json.as_bytes()).expect("fixture json")
}

fn heat(target: &str) -> Value {
    raw(&format!(
        r#"{{"entity_id": "climate.hall", "state": "heat", "attributes": {{"temperature": {target},
        "current_temperature": 69, "min_temp": 45, "max_temp": 90, "target_temp_step": 1}}}}"#
    ))
}

fn refused_reason(items: &[(&'static str, Value)]) -> String {
    items
        .iter()
        .find(|(k, _)| *k == "reason")
        .map(|(_, v)| text(v))
        .unwrap_or_default()
}

#[test]
fn a_step_adds_to_the_target_the_thermostat_holds() {
    assert_eq!(
        target("hall/thermostat", STEP, 2.0, &heat("70")).unwrap(),
        Ok(72.0)
    );
    assert_eq!(
        target("hall/thermostat", STEP, -2.0, &heat("70")).unwrap(),
        Ok(68.0)
    );
}

#[test]
fn a_set_is_the_target_itself_rounded_to_the_entity_step() {
    assert_eq!(
        target("hall/thermostat", SET, 71.4, &heat("70")).unwrap(),
        Ok(71.0)
    );
    let half = raw(
        r#"{"state": "heat", "attributes": {"temperature": 21, "min_temp": 7, "max_temp": 35}}"#,
    );
    assert_eq!(
        target("hall/thermostat", SET, 21.3, &half).unwrap(),
        Ok(21.5)
    );
}

#[test]
fn a_target_outside_the_entity_band_is_refused_with_its_bounds() {
    let refused = target("hall/thermostat", STEP, 8.0, &heat("85"))
        .unwrap()
        .unwrap_err();
    assert_eq!(refused_reason(&refused), "setpoint_out_of_range");
    let max = refused
        .iter()
        .find(|(k, _)| *k == "max")
        .map(|(_, v)| text(v));
    assert_eq!(max.as_deref(), Some("90"));
}

#[test]
fn the_hard_band_holds_when_the_upstream_names_no_bounds() {
    let bare = raw(r#"{"state": "heat", "attributes": {"temperature": 90}}"#);
    let refused = target("hall/thermostat", STEP, 9.0, &bare)
        .unwrap()
        .unwrap_err();
    assert_eq!(refused_reason(&refused), "setpoint_out_of_range");
}

#[test]
fn a_range_or_an_off_thermostat_has_no_single_setpoint() {
    let range = raw(
        r#"{"state": "heat_cool", "attributes": {"target_temp_low": 68, "target_temp_high": 74}}"#,
    );
    let refused = target("hall/thermostat", STEP, 1.0, &range)
        .unwrap()
        .unwrap_err();
    assert_eq!(refused_reason(&refused), "no_setpoint");
}

#[test]
fn the_value_check_refuses_a_missing_zero_or_wild_value_before_any_read() {
    assert!(value_problem(SET, None).is_some());
    assert!(value_problem(SET, Some(&int(150))).is_some());
    assert!(value_problem(SET, Some(&int(0))).is_some());
    assert!(value_problem(SET, Some(&int(72))).is_none());
    assert!(value_problem(STEP, Some(&int(0))).is_some());
    assert!(value_problem(STEP, Some(&int(-12))).is_some());
    assert!(value_problem(STEP, Some(&py::float(-2.0))).is_none());
}

#[test]
fn the_summary_names_the_target_and_the_room_temperature() {
    let out = summary(&heat("70")).unwrap();
    assert_eq!(out.get("target").map(text).as_deref(), Some("70"));
    assert_eq!(out.get("temperature").map(text).as_deref(), Some("69"));
    assert_eq!(out.get("state").map(text).as_deref(), Some("heat"));
}
