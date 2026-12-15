use relay_protocol::AssistantContent;
use serde_json::{Value, json};

use super::{BridgeError, ReasoningField, decode_error, invalid, unrepresentable};

const DISABLED_REASONING: &str = "reasoning field is not enabled or has no protocol representation";

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ReasoningConfig {
    pub(super) field: ReasoningField,
    pub(super) details: bool,
    pub(super) opaque: bool,
}

pub(super) const OPAQUE_FIELD: &str = "reasoning_opaque";

pub(super) enum WireReasoning<'a> {
    Plain(Option<&'a str>),
    Details(Vec<ReasoningDetail<'a>>),
}

pub(super) struct ReasoningDetail<'a> {
    pub(super) index: Option<usize>,
    pub(super) value: DetailValue<'a>,
}

#[derive(Clone, Copy)]
pub(super) enum DetailValue<'a> {
    Text {
        text: Option<&'a str>,
        signature: Option<&'a str>,
    },
    Summary(&'a str),
    Encrypted(&'a str),
}

fn plain_alias_fragments<'a>(
    details: impl Iterator<Item = DetailValue<'a>> + Clone,
) -> impl Iterator<Item = &'a str> {
    let has_text = details
        .clone()
        .any(|detail| matches!(detail, DetailValue::Text { text: Some(_), .. }));
    details.filter_map(move |detail| match detail {
        DetailValue::Text { text, .. } if has_text => text,
        DetailValue::Summary(summary) if !has_text => Some(summary),
        _ => None,
    })
}

impl ReasoningConfig {
    /// Decodes plain or structured reasoning and the opaque carrier into content items.
    pub(super) fn decode_content(
        self,
        value: &Value,
        path: &str,
        id: &str,
    ) -> Result<Vec<AssistantContent>, BridgeError> {
        let wire = self.decode(value, path, false)?;
        let opaque = self.decode_opaque(value, path)?;
        if opaque.is_some() && matches!(wire, WireReasoning::Details(_)) {
            return Err(invalid(
                &format!("{path}/{OPAQUE_FIELD}"),
                "reasoning opaque carrier cannot accompany reasoning details",
            ));
        }
        let mut content = wire.into_content(id);
        if let Some(opaque) = opaque {
            match content.first_mut() {
                Some(AssistantContent::Reasoning { opaque: slot, .. }) => {
                    *slot = Some(opaque.into());
                }
                _ => content.push(AssistantContent::Reasoning {
                    id: format!("{id}:0"),
                    provider_id: None,
                    text: None,
                    summary: Vec::new(),
                    opaque: Some(opaque.into()),
                }),
            }
        }
        Ok(content)
    }

    pub(super) fn decode_opaque<'a>(
        self,
        value: &'a Value,
        path: &str,
    ) -> Result<Option<&'a str>, BridgeError> {
        let Some(carrier) = value.get(OPAQUE_FIELD).filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        if !self.opaque {
            return Ok(None);
        }
        let path = format!("{path}/{OPAQUE_FIELD}");
        carrier
            .as_str()
            .filter(|carrier| !carrier.is_empty())
            .map(Some)
            .ok_or_else(|| invalid(&path, "expected a nonempty reasoning opaque string"))
    }

    pub(super) fn decode<'a>(
        self,
        value: &'a Value,
        path: &str,
        streaming: bool,
    ) -> Result<WireReasoning<'a>, BridgeError> {
        let value = value
            .as_object()
            .ok_or_else(|| invalid(path, "expected message or delta object"))?;
        let mut plain = None;
        for name in ["reasoning_content", "reasoning"] {
            let Some(value) = value.get(name).filter(|value| !value.is_null()) else {
                continue;
            };
            let path = format!("{path}/{name}");
            let text = value
                .as_str()
                .ok_or_else(|| invalid(&path, "expected reasoning string"))?;
            if self.field.name() != Some(name) {
                return Err(unrepresentable(&path, DISABLED_REASONING));
            }
            plain = Some(text);
        }
        let Some(details) = value
            .get("reasoning_details")
            .filter(|value| !value.is_null())
        else {
            return Ok(WireReasoning::Plain(plain));
        };
        let details_path = format!("{path}/reasoning_details");
        let details = details
            .as_array()
            .ok_or_else(|| invalid(&details_path, "expected reasoning details array"))?;
        if details.is_empty() {
            return Ok(WireReasoning::Plain(plain));
        }
        if !self.details {
            return Err(unrepresentable(&details_path, DISABLED_REASONING));
        }
        let details = details
            .iter()
            .enumerate()
            .map(|(position, entry)| {
                decode_detail(entry, &format!("{details_path}/{position}"), streaming)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(plain) = plain {
            let conflict = || {
                invalid(
                    &details_path,
                    "plain reasoning does not match reasoning details display",
                )
            };
            let mut remainder = plain;
            for fragment in plain_alias_fragments(details.iter().map(|detail| detail.value)) {
                remainder = remainder.strip_prefix(fragment).ok_or_else(conflict)?;
            }
            if !remainder.is_empty() {
                return Err(conflict());
            }
        }
        Ok(WireReasoning::Details(details))
    }
}

fn decode_detail<'a>(
    entry: &'a Value,
    path: &str,
    streaming: bool,
) -> Result<ReasoningDetail<'a>, BridgeError> {
    let entry = entry
        .as_object()
        .ok_or_else(|| invalid(path, "expected reasoning detail object"))?;
    let string = |name: &str| {
        entry
            .get(name)
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| invalid(&format!("{path}/{name}"), "expected string"))
            })
            .transpose()
    };
    let required_string = |name| {
        string(name)?.ok_or_else(|| invalid(&format!("{path}/{name}"), "required string missing"))
    };
    if entry.contains_key("id") {
        return Err(unrepresentable(
            &format!("{path}/id"),
            "reasoning detail ID cannot be replayed",
        ));
    }
    string("format")?;
    let index = entry
        .get("index")
        .map(|value| {
            value
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .ok_or_else(|| {
                    invalid(&format!("{path}/index"), "expected nonnegative array index")
                })
        })
        .transpose()?;
    let (value, fields): (_, &[_]) = match required_string("type")? {
        "reasoning.text" => {
            let text = if streaming && entry.get("text").is_none_or(Value::is_null) {
                None
            } else {
                Some(required_string("text")?)
            };
            let signature = match entry.get("signature") {
                Some(Value::Null) => None,
                _ => string("signature")?,
            };
            if text.is_none() && signature.is_none() {
                return Err(invalid(
                    path,
                    "expected reasoning text or a signature update",
                ));
            }
            (
                DetailValue::Text { text, signature },
                &["text", "signature"],
            )
        }
        "reasoning.summary" => (
            DetailValue::Summary(required_string("summary")?),
            &["summary"],
        ),
        "reasoning.encrypted" => (DetailValue::Encrypted(required_string("data")?), &["data"]),
        _ => {
            return Err(unrepresentable(
                &format!("{path}/type"),
                "unsupported reasoning detail type",
            ));
        }
    };
    if let Some(key) = entry.keys().find(|key| {
        !["type", "format", "index"].contains(&key.as_str()) && !fields.contains(&key.as_str())
    }) {
        return Err(unrepresentable(
            &format!("{path}/{key}"),
            "unsupported reasoning detail field",
        ));
    }
    Ok(ReasoningDetail { index, value })
}

pub(super) fn as_decode_error(error: BridgeError) -> BridgeError {
    match error {
        BridgeError::Conversion(error) => decode_error(&error.path, error.message),
        error => error,
    }
}

impl WireReasoning<'_> {
    pub(super) fn into_content(self, id: &str) -> Vec<AssistantContent> {
        let item = |index, text: Option<&str>, summary: Vec<_>, opaque: Option<&str>| {
            AssistantContent::Reasoning {
                id: format!("{id}:{index}"),
                provider_id: None,
                text: text.map(str::to_owned),
                summary,
                opaque: opaque.map(str::to_owned),
            }
        };
        match self {
            Self::Plain(text) => text
                .map(|text| item(0, Some(text), Vec::new(), None))
                .into_iter()
                .collect(),
            Self::Details(details) => details
                .into_iter()
                .enumerate()
                .map(|(index, detail)| match detail.value {
                    DetailValue::Text { text, signature } => {
                        item(index, text, Vec::new(), signature)
                    }
                    DetailValue::Summary(summary) => item(index, None, vec![summary.into()], None),
                    DetailValue::Encrypted(opaque) => item(index, None, Vec::new(), Some(opaque)),
                })
                .collect(),
        }
    }
}

pub(super) fn append_details<'a>(
    details: &mut Vec<DetailValue<'a>>,
    text: Option<&'a str>,
    summaries: impl IntoIterator<Item = &'a String>,
    opaque: Option<&'a str>,
) {
    details.extend(
        summaries
            .into_iter()
            .map(|summary| DetailValue::Summary(summary)),
    );
    if text.is_some() {
        details.push(DetailValue::Text {
            text,
            signature: opaque,
        });
    } else if let Some(opaque) = opaque {
        details.push(DetailValue::Encrypted(opaque));
    }
}

pub(super) fn write_details(
    message: &mut Value,
    field: ReasoningField,
    details: Vec<DetailValue<'_>>,
    index_offset: usize,
) {
    if details.is_empty() {
        return;
    }
    if let Some(name) = field.name()
        && let mut fragments = plain_alias_fragments(details.iter().copied())
        && let Some(first) = fragments.next()
    {
        let mut display = first.to_owned();
        display.extend(fragments);
        message[name] = json!(display);
    }
    let entries = details
        .into_iter()
        .enumerate()
        .map(|(position, detail)| {
            let mut entry = match detail {
                DetailValue::Text { text, signature } => {
                    let mut entry = json!({"type":"reasoning.text","format":"unknown","text":text});
                    if let Some(signature) = signature {
                        entry["signature"] = json!(signature);
                    }
                    entry
                }
                DetailValue::Summary(summary) => {
                    json!({"type":"reasoning.summary","format":"unknown","summary":summary})
                }
                DetailValue::Encrypted(data) => {
                    json!({"type":"reasoning.encrypted","format":"unknown","data":data})
                }
            };
            entry["index"] = json!(index_offset + position);
            entry
        })
        .collect();
    message["reasoning_details"] = Value::Array(entries);
}
