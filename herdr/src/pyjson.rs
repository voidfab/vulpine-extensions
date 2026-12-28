pub use vulpine_pyjson::pyjson::*;

pub fn dump_str(out: &mut String, s: &[u32], ensure_ascii: bool) {
    vulpine_pyjson::pyjson::dump_str_with(out, s, ensure_ascii);
}

pub fn dumps(value: &Value, ensure_ascii: bool) -> String {
    vulpine_pyjson::pyjson::dumps_ascii(value, ensure_ascii)
}

pub fn repr_str(s: &str) -> String {
    vulpine_pyjson::pyjson::repr_str_ascii(s)
}
