use std::ops::Range;

use wefti_json::Value;

use crate::{
    SemanticInlayHint,
    analysis::Document,
    json::{get, object},
    position::{Position, PositionEncoding},
};

pub(crate) const MAX_HINTS: usize = 1024;

pub(crate) fn endpoints(params: &Value) -> Option<(Position, Position)> {
    let range = get(params, "range")?;
    let start = Position::parse(get(range, "start")?)?;
    let end = Position::parse(get(range, "end")?)?;
    ((start.line, start.character) <= (end.line, end.character)).then_some((start, end))
}

pub(crate) fn byte_range(
    doc: &Document,
    (start, end): (Position, Position),
    encoding: PositionEncoding,
) -> Option<Range<usize>> {
    let offset = |position| doc.lines.edit_offset(&doc.text, position, encoding);
    Some(offset(start)?..offset(end)?)
}

fn label(text: &str) -> String {
    const LIMIT: usize = 40;
    let mut chars = text.chars().map(|c| {
        if c.is_control()
            || matches!(
                c,
                '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{2028}' | '\u{2029}'
                    | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
        {
            ' '
        } else {
            c
        }
    });
    let mut label: String = chars.by_ref().take(LIMIT).collect();
    if chars.next().is_some() {
        if let Some((end, _)) = label.char_indices().nth(LIMIT - 3) {
            label.truncate(end);
        }
        label.push_str("...");
    }
    label
}

pub(crate) fn render(
    doc: &Document,
    mut hints: Vec<SemanticInlayHint>,
    range: Range<usize>,
    encoding: PositionEncoding,
) -> Value {
    hints.sort_by_key(|hint| hint.offset);
    Value::Array(
        hints
            .into_iter()
            .filter(|hint| range.contains(&hint.offset))
            .filter_map(|hint| {
                let position = doc.lines.exact_position(&doc.text, hint.offset, encoding)?;
                let padding = if hint.before {
                    "paddingRight"
                } else {
                    "paddingLeft"
                };
                Some(object([
                    ("position", position.json()),
                    ("label", Value::string(label(&hint.label))),
                    (padding, Value::Bool(true)),
                ]))
            })
            .take(MAX_HINTS)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::label;

    #[test]
    fn replaces_bidi_formatting_in_inlay_labels() {
        assert_eq!(
            label(
                "=\u{061c}\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}value"
            ),
            "=            value"
        );
    }
}
