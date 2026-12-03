//! Rendering of `frankenphp_log()` attributes in the format of Go's slog text
//! handler, so logs read the same as upstream: `"key int"=1 err="[a v]"`.

use crate::value::{ArrayKey, PhpValue};

/// Renders the attributes array as ` key=value` pairs, in array order.
pub(crate) fn render_attrs(attrs: &PhpValue) -> String {
    let PhpValue::Array(entries) = attrs else {
        return String::new();
    };

    let mut out = String::new();
    for (key, value) in entries {
        out.push(' ');
        out.push_str(&quote(&key_string(key)));
        out.push('=');
        out.push_str(&quote(&go_value(value)));
    }
    out
}

fn key_string(key: &ArrayKey) -> String {
    match key {
        ArrayKey::Int(i) => i.to_string(),
        ArrayKey::String(s) => String::from_utf8_lossy(s).into_owned(),
    }
}

fn is_list(entries: &[(ArrayKey, PhpValue)]) -> bool {
    entries
        .iter()
        .enumerate()
        .all(|(i, (k, _))| *k == ArrayKey::Int(i as i64))
}

/// Formats a value like Go's `%v` of the value upstream converts it to.
fn go_value(value: &PhpValue) -> String {
    match value {
        PhpValue::Null => "<nil>".to_owned(),
        PhpValue::Bool(b) => b.to_string(),
        PhpValue::Int(i) => i.to_string(),
        PhpValue::Float(f) => f.to_string(),
        PhpValue::String(s) => String::from_utf8_lossy(s).into_owned(),
        PhpValue::Array(entries) if is_list(entries) => {
            let items: Vec<String> = entries.iter().map(|(_, v)| go_value(v)).collect();
            format!("[{}]", items.join(" "))
        }
        PhpValue::Array(entries) => {
            // Go prints maps sorted by key.
            let mut items: Vec<(String, String)> = entries
                .iter()
                .map(|(k, v)| (key_string(k), go_value(v)))
                .collect();
            items.sort();
            let items: Vec<String> = items.into_iter().map(|(k, v)| format!("{k}:{v}")).collect();
            format!("map[{}]", items.join(" "))
        }
    }
}

/// Quotes a key or value when slog would.
fn quote(s: &str) -> String {
    let needs_quotes = s.is_empty()
        || s.chars()
            .any(|c| c == ' ' || c == '=' || c == '"' || c.is_control() || !c.is_ascii_graphic());
    if needs_quotes {
        format!("{s:?}")
    } else {
        s.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_like_slog() {
        let attrs = PhpValue::Array(vec![
            (ArrayKey::from("key int"), PhpValue::Int(1)),
            (
                ArrayKey::from("err"),
                PhpValue::list([PhpValue::from("a"), PhpValue::from("v")]),
            ),
            (ArrayKey::Int(8), PhpValue::Null),
            (ArrayKey::from("key string"), PhpValue::from("string")),
        ]);
        assert_eq!(
            render_attrs(&attrs),
            r#" "key int"=1 err="[a v]" 8=<nil> "key string"=string"#
        );
    }
}
