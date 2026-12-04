use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportFormat {
    Csv,
    Json,
    Html,
}

impl ReportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Html => "html",
        }
    }
}

pub fn render_report<T: Serialize>(
    title: &str,
    generated_at: DateTime<Utc>,
    data: &T,
    format: ReportFormat,
) -> Result<Vec<u8>, String> {
    let data = serde_json::to_value(data).map_err(|error| error.to_string())?;
    let generated_at = generated_at.to_rfc3339();
    let output = match format {
        ReportFormat::Json => serde_json::to_vec_pretty(&serde_json::json!({
            "report": title,
            "generated_at_utc": generated_at,
            "data": data
        }))
        .map_err(|error| error.to_string())?,
        ReportFormat::Csv => render_csv(title, &generated_at, &data).into_bytes(),
        ReportFormat::Html => render_html(title, &generated_at, &data).into_bytes(),
    };
    Ok(output)
}

fn rows(value: &Value) -> Vec<Map<String, Value>> {
    match value {
        Value::Array(values) => values
            .iter()
            .map(|value| match value {
                Value::Object(object) => object.clone(),
                other => Map::from_iter([("value".to_owned(), other.clone())]),
            })
            .collect(),
        Value::Object(object) => vec![object.clone()],
        Value::Null => Vec::new(),
        other => vec![Map::from_iter([("value".to_owned(), other.clone())])],
    }
}

fn render_csv(title: &str, generated_at: &str, value: &Value) -> String {
    let rows = rows(value);
    let columns = rows
        .iter()
        .flat_map(|row| row.keys().cloned())
        .collect::<BTreeSet<_>>();
    let mut output = String::new();
    output.push_str("report_title,generated_at_utc,record_index");
    for column in &columns {
        output.push(',');
        output.push_str(&csv_field(column));
    }
    output.push('\n');
    if rows.is_empty() {
        output.push_str(&csv_field(title));
        output.push(',');
        output.push_str(&csv_field(generated_at));
        output.push_str(",\n");
        return output;
    }
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            output.push('\n');
        }
        output.push_str(&csv_field(title));
        output.push(',');
        output.push_str(&csv_field(generated_at));
        output.push(',');
        output.push_str(&index.to_string());
        for column in &columns {
            output.push(',');
            output.push_str(&csv_field(
                &row.get(column).map(value_text).unwrap_or_default(),
            ));
        }
    }
    output.push('\n');
    output
}

fn value_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(value) => value.clone(),
        other => other.to_string(),
    }
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

fn render_html(title: &str, generated_at: &str, value: &Value) -> String {
    let rows = rows(value);
    let columns = rows
        .iter()
        .flat_map(|row| row.keys().cloned())
        .collect::<BTreeSet<_>>();
    let mut output = String::from(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>",
    );
    output.push_str(&html_escape(title));
    output.push_str("</title><style>body{font:14px Segoe UI,Arial,sans-serif;margin:2rem;color:#17212f;background:#f5f7fa}h1{font-size:1.5rem}p{color:#526173}table{border-collapse:collapse;width:100%;background:#fff}th,td{border:1px solid #d5dce5;padding:.5rem;text-align:left;vertical-align:top}th{background:#e8eef5;position:sticky;top:0}td{overflow-wrap:anywhere}code{font-family:Consolas,monospace}</style></head><body><h1>");
    output.push_str(&html_escape(title));
    output.push_str("</h1><p>Generated at ");
    output.push_str(&html_escape(generated_at));
    output.push_str(" (UTC)</p><table><thead><tr>");
    for column in &columns {
        output.push_str("<th>");
        output.push_str(&html_escape(column));
        output.push_str("</th>");
    }
    output.push_str("</tr></thead><tbody>");
    for row in rows {
        output.push_str("<tr>");
        for column in &columns {
            output.push_str("<td>");
            if let Some(value) = row.get(column) {
                output.push_str(&html_escape(&value_text(value)));
            }
            output.push_str("</td>");
        }
        output.push_str("</tr>");
    }
    output.push_str("</tbody></table></body></html>");
    output
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    #[derive(Serialize)]
    struct Example {
        name: String,
        optional: Option<u32>,
    }

    #[test]
    fn exports_csv_json_and_standalone_html_with_utf8_metadata() {
        let data = vec![Example {
            name: "Café, <disk>".to_owned(),
            optional: None,
        }];
        let generated_at = Utc::now();
        let csv = String::from_utf8(
            render_report("Disk inventory", generated_at, &data, ReportFormat::Csv).unwrap(),
        )
        .unwrap();
        assert!(csv.contains("generated_at_utc"));
        assert!(csv.contains("\"Café, <disk>\""));
        assert!(csv.contains("Disk inventory"));

        let json = String::from_utf8(
            render_report("Disk inventory", generated_at, &data, ReportFormat::Json).unwrap(),
        )
        .unwrap();
        assert!(json.contains("generated_at_utc"));
        assert!(json.contains("Café, <disk>"));

        let html = String::from_utf8(
            render_report("Disk <inventory>", generated_at, &data, ReportFormat::Html).unwrap(),
        )
        .unwrap();
        assert!(html.contains("Disk &lt;inventory&gt;"));
        assert!(html.contains("Café, &lt;disk&gt;"));
        assert!(!html.contains("https://"));
        assert!(html.contains("<meta charset=\"utf-8\">"));
    }
}
