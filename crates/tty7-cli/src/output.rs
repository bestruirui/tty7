use unicode_width::UnicodeWidthStr;

pub fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| UnicodeWidthStr::width(*h)).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(UnicodeWidthStr::width(cell.as_str()));
            }
        }
    }
    let mut out = String::new();
    render_row(&mut out, &mut header.iter().map(|h| h.to_string()), &widths);
    for row in rows {
        render_row(&mut out, &mut row.iter().cloned(), &widths);
    }
    out
}

fn render_row(out: &mut String, cells: &mut dyn Iterator<Item = String>, widths: &[usize]) {
    let mut line = String::new();
    for (i, cell) in cells.enumerate() {
        if i > 0 {
            line.push_str("  ");
        }
        line.push_str(&cell);
        let pad = widths
            .get(i)
            .copied()
            .unwrap_or(0)
            .saturating_sub(UnicodeWidthStr::width(cell.as_str()));
        line.push_str(&" ".repeat(pad));
    }
    out.push_str(line.trim_end());
    out.push('\n');
}

pub fn state(value: &serde_json::Value) -> String {
    use serde_json::Value;
    match value {
        Value::Array(items) => {
            let Some(first) = items.first() else {
                return String::new();
            };
            let Some(fields) = first.as_object() else {
                return items.iter().map(state).collect::<Vec<_>>().join("\n") + "\n";
            };
            let keys = fields
                .keys()
                .filter(|key| {
                    items.iter().any(|item| {
                        item.get(*key)
                            .is_some_and(|value| !value.is_array() && !value.is_object())
                    })
                })
                .cloned()
                .collect::<Vec<_>>();
            let headers = keys.iter().map(String::as_str).collect::<Vec<_>>();
            let rows = items
                .iter()
                .map(|item| {
                    keys.iter()
                        .map(|key| match item.get(key) {
                            Some(Value::String(value)) => value.clone(),
                            Some(Value::Null) | None => "-".to_owned(),
                            Some(value) => value.to_string(),
                        })
                        .collect()
                })
                .collect::<Vec<Vec<String>>>();
            table(&headers, &rows)
        }
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| {
                if value.is_array() || value.is_object() {
                    format!("{name}:\n{}", state(value))
                } else {
                    format!(
                        "{name}: {}\n",
                        value
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| value.to_string())
                    )
                }
            })
            .collect(),
        Value::String(value) => value.clone(),
        Value::Null => String::new(),
        value => value.to_string(),
    }
}
