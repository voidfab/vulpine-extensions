//! Shared camera map across Frigate and Ring.

use std::collections::BTreeMap;
use std::path::Path;

use crate::net::PyErr;
use crate::py::{self, dict, get, or_dict, s, set};
use crate::pyjson::{self, lossy, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CameraSource {
    Frigate,
    Ring,
}

impl CameraSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Frigate => "frigate",
            Self::Ring => "ring",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraEntry {
    pub source: CameraSource,
    pub camera: String,
    pub subject: String,
    pub room: Option<String>,
    pub place: Option<String>,
    pub number: Option<u32>,
    pub duplicate_number: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateCamera {
    pub source: CameraSource,
    pub camera: String,
    pub subject: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateNumber {
    pub number: u32,
    pub cameras: Vec<DuplicateCamera>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CameraMap {
    pub cameras: Vec<CameraEntry>,
    pub duplicate_numbers: Vec<DuplicateNumber>,
}

impl CameraMap {
    pub fn has_duplicates(&self) -> bool {
        !self.duplicate_numbers.is_empty()
    }

    pub fn duplicate_number_values(&self) -> Vec<u32> {
        self.duplicate_numbers.iter().map(|d| d.number).collect()
    }

    pub fn duplicates_value(&self) -> Value {
        Value::List(
            self.duplicate_numbers
                .iter()
                .map(|dup| {
                    dict(vec![
                        ("number", py::int(i64::from(dup.number))),
                        (
                            "cameras",
                            Value::List(
                                dup.cameras
                                    .iter()
                                    .map(|cam| {
                                        dict(vec![
                                            ("source", s(cam.source.as_str())),
                                            ("camera", s(&cam.camera)),
                                            ("subject", s(&cam.subject)),
                                        ])
                                    })
                                    .collect(),
                            ),
                        ),
                    ])
                })
                .collect(),
        )
    }
}

fn opt_text(spec: &Value, key: &str) -> Result<Option<String>, PyErr> {
    Ok(get(spec, key)?
        .filter(|v| v.truthy())
        .map(py::text)
        .filter(|t| !t.is_empty()))
}

pub fn camera_number(spec: &Value, subject: &str) -> Option<u32> {
    if let Some(Value::Int(digits)) = spec.get("number") {
        let n = digits.parse::<u32>().ok()?;
        return (1..1000).contains(&n).then_some(n);
    }
    let digits = subject.strip_prefix("camera-")?;
    if digits.is_empty() || digits.len() > 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = digits.parse::<u32>().ok()?;
    (1..1000).contains(&n).then_some(n)
}

pub fn from_home_map(home: &Value) -> Result<CameraMap, PyErr> {
    let mut cameras = Vec::new();
    let frigate = or_dict(get(home, "frigate")?);
    let frigate_cameras = or_dict(get(&frigate, "cameras")?);
    for (key, spec) in py::items(&frigate_cameras)? {
        if !matches!(spec, Value::Dict(_)) {
            continue;
        }
        let camera = lossy(&key);
        let subject = opt_text(&spec, "subject")?.unwrap_or_else(|| camera.clone());
        let number = camera_number(&spec, &subject);
        cameras.push(CameraEntry {
            source: CameraSource::Frigate,
            camera,
            subject,
            room: opt_text(&spec, "room")?,
            place: opt_text(&spec, "place")?,
            number,
            duplicate_number: false,
        });
    }
    let ring = or_dict(get(home, "ring")?);
    let ring_enabled = ring.get("enabled").is_none_or(Value::truthy);
    if ring_enabled {
        let ring_cameras = or_dict(get(&ring, "cameras")?);
        for (key, spec) in py::items(&ring_cameras)? {
            if !matches!(spec, Value::Dict(_)) {
                continue;
            }
            let Some(subject) = opt_text(&spec, "subject")? else {
                continue;
            };
            let number = camera_number(&spec, &subject);
            cameras.push(CameraEntry {
                source: CameraSource::Ring,
                camera: lossy(&key),
                subject,
                room: opt_text(&spec, "room")?,
                place: opt_text(&spec, "place")?,
                number,
                duplicate_number: false,
            });
        }
    }
    let mut by_number: BTreeMap<u32, Vec<DuplicateCamera>> = BTreeMap::new();
    for entry in &cameras {
        if let Some(number) = entry.number {
            by_number.entry(number).or_default().push(DuplicateCamera {
                source: entry.source,
                camera: entry.camera.clone(),
                subject: entry.subject.clone(),
            });
        }
    }
    let duplicate_numbers: Vec<DuplicateNumber> = by_number
        .into_iter()
        .filter(|(_, list)| list.len() > 1)
        .map(|(number, cameras)| DuplicateNumber { number, cameras })
        .collect();
    for entry in &mut cameras {
        if let Some(number) = entry.number {
            entry.duplicate_number = duplicate_numbers.iter().any(|d| d.number == number);
        }
    }
    Ok(CameraMap {
        cameras,
        duplicate_numbers,
    })
}

pub fn from_json(text: &str) -> Result<CameraMap, PyErr> {
    let value = py::loads(&pyjson::str_of(text))?;
    from_home_map(&value)
}

pub fn load_file(path: &Path) -> Result<CameraMap, PyErr> {
    let raw = crate::home::read_text(&path.to_string_lossy())?;
    let value = py::loads(&raw)?;
    from_home_map(&value)
}

pub fn attach_duplicate_numbers(home: &Value, out: &mut Value) -> Result<(), PyErr> {
    let map = from_home_map(home)?;
    if map.has_duplicates() {
        set(out, "has_duplicate_camera_numbers", Value::Bool(true));
        set(out, "duplicate_camera_numbers", map.duplicates_value());
    }
    Ok(())
}

#[cfg(test)]
#[path = "camera_map_tests.rs"]
mod tests;
