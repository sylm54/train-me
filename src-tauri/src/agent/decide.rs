//! `tm.agent.decide` — a cheap constrained classifier over the provider
//! layer (design §9.3).
//!
//! One non-streaming completion, temperature 0, a tight system prompt
//! demanding strict JSON of the `Decision` shape; the reply is parsed,
//! clamped, and validated (the chosen label must be one the caller
//! offered). **Local fallback whenever there is no model/key or any
//! error**: deterministic constants, no scoring machinery — a fallback's
//! only honest signal is its `source`. Full mid-session `agent.ask`
//! stays out of scope; this is classify/route/yesno/probability only.

use std::path::Path;

use rig_core as rig;
use rig::completion::{CompletionRequest, AssistantContent};

use crate::settings::AgentSettings;

use super::providers;

/// The `Decision` JSON shape bodies receive (`tm.d.ts` is the contract):
/// `{ kind, label?, yes?, p?, confidence, source }`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Decision {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p: Option<f64>,
    pub confidence: f64,
    pub source: DecisionSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DecisionSource {
    Model,
    Local,
}

/// The request kinds (`DecisionRequest` in `tm.d.ts`). Parse failures are
/// caller bugs — `decide` rejects them loudly instead of falling back.
#[derive(Debug, Clone, PartialEq)]
pub enum DecisionRequest {
    Classify { labels: Vec<String>, context: String },
    Route { options: Vec<String>, context: String },
    YesNo { question: String, context: String },
    Probability { statement: String, context: String },
}

impl DecisionRequest {
    pub fn kind(&self) -> &'static str {
        match self {
            DecisionRequest::Classify { .. } => "classify",
            DecisionRequest::Route { .. } => "route",
            DecisionRequest::YesNo { .. } => "yesno",
            DecisionRequest::Probability { .. } => "probability",
        }
    }

    /// Parse from the op's JSON (a `DecisionRequest` object). `Err` for
    /// anything malformed — the promise rejects, it does not fall back.
    pub fn from_json(v: &serde_json::Value) -> Result<Self, String> {
        let obj = v
            .as_object()
            .ok_or("decide: request must be an object")?;
        let kind = obj
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .ok_or("decide: request.kind must be a string")?;
        let string_list = |key: &str| -> Result<Vec<String>, String> {
            match obj.get(key) {
                Some(serde_json::Value::Array(items)) if !items.is_empty() => items
                    .iter()
                    .map(|i| {
                        i.as_str()
                            .map(str::to_string)
                            .ok_or(format!("decide: {key} entries must be strings"))
                    })
                    .collect(),
                _ => Err(format!("decide: request.{key} must be a non-empty array of strings")),
            }
        };
        let context = |key: &str| -> Result<String, String> {
            obj.get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .ok_or(format!("decide: request.{key} must be a string"))
        };
        match kind {
            "classify" => Ok(DecisionRequest::Classify {
                labels: string_list("labels")?,
                context: context("context")?,
            }),
            "route" => Ok(DecisionRequest::Route {
                options: string_list("options")?,
                context: context("context")?,
            }),
            "yesno" => Ok(DecisionRequest::YesNo {
                question: context("question")?,
                context: context("context")?,
            }),
            "probability" => Ok(DecisionRequest::Probability {
                statement: context("statement")?,
                context: context("context")?,
            }),
            other => Err(format!(
                "decide: unknown kind `{other}` (classify, route, yesno, probability)"
            )),
        }
    }

    /// The user-side prompt text (the context plus what to decide).
    fn prompt(&self) -> String {
        match self {
            DecisionRequest::Classify { labels, context } => format!(
                "Labels: {}\n\nContext:\n{}",
                labels.join(", "),
                context
            ),
            DecisionRequest::Route { options, context } => format!(
                "Options: {}\n\nContext:\n{}",
                options.join(", "),
                context
            ),
            DecisionRequest::YesNo {
                question,
                context,
            } => format!("Question: {question}\n\nContext:\n{context}"),
            DecisionRequest::Probability {
                statement,
                context,
            } => format!("Statement: {statement}\n\nContext:\n{context}"),
        }
    }
}

/// The system prompt: strict JSON, nothing else.
fn system_prompt(req: &DecisionRequest) -> String {
    let choices = |list: &[String]| {
        list.iter()
            .map(|l| format!("\"{l}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let shape = match req {
        DecisionRequest::Classify { labels, .. } => {
            format!("{{\"label\": <one of: {}>, \"confidence\": <0..1>}}", choices(labels))
        }
        DecisionRequest::Route { options, .. } => {
            format!("{{\"label\": <one of: {}>, \"confidence\": <0..1>}}", choices(options))
        }
        DecisionRequest::YesNo { .. } => {
            "{\"yes\": true|false, \"confidence\": <0..1>}".to_string()
        }
        DecisionRequest::Probability { .. } => {
            "{\"p\": <0..1>, \"confidence\": <0..1>}".to_string()
        }
    };
    format!(
        "You are a constrained classifier. Answer with ONLY a JSON object of the shape \
         {shape} — no prose, no markdown fences. \"confidence\" reflects how sure you are."
    )
}

/// Run one decide request. `Ok` always unless the REQUEST itself is
/// malformed; every model-side failure degrades to the local fallback.
pub async fn decide(data_dir: &Path, req: serde_json::Value) -> Result<serde_json::Value, String> {
    let parsed = DecisionRequest::from_json(&req)?;
    let settings = AgentSettings::load(&data_dir.join("settings.json"));
    let decision = match providers::build(&settings, "decide") {
        Err(_) => local_fallback(&parsed),
        Ok(handle) => match complete(handle, &parsed).await {
            Some(d) => d,
            None => local_fallback(&parsed),
        },
    };
    serde_json::to_value(decision).map_err(|e| e.to_string())
}

/// One non-streaming completion → parsed Decision, or None on ANY
/// failure (network, shape, validation) — the caller falls back.
async fn complete(handle: providers::ModelHandle, req: &DecisionRequest) -> Option<Decision> {
    let request = CompletionRequest {
        model: Some(handle.model.clone()),
        preamble: Some(system_prompt(req)),
        chat_history: vec![rig::completion::Message::user(req.prompt())],
        documents: Vec::new(),
        tools: Vec::new(),
        temperature: Some(0.0),
        max_tokens: Some(200),
        tool_choice: None,
        // Deliberately no reasoning-effort params: a classifier wants the
        // cheap direct answer, not a reasoning pass.
        additional_params: None,
        output_schema: None,
        record_telemetry_content: false,
    };
    let resp = handle.completion(request).await.ok()?;
    let text: String = resp
        .choice
        .iter()
        .filter_map(|c| match c {
            AssistantContent::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    parse_decision(req, text.trim())
}

/// Parse + clamp + validate a model reply. Any failure → None (local
/// fallback follows).
pub fn parse_decision(req: &DecisionRequest, raw: &str) -> Option<Decision> {
    let value = extract_json(raw)?;
    let obj = value.as_object()?;
    let confidence = clamp01(obj.get("confidence")?.as_f64()?);
    match req {
        DecisionRequest::Classify { labels, .. } | DecisionRequest::Route { options: labels, .. } => {
            let label = obj.get("label")?.as_str()?.to_string();
            if !labels.contains(&label) {
                return None;
            }
            Some(Decision {
                kind: req.kind().into(),
                label: Some(label),
                yes: None,
                p: None,
                confidence,
                source: DecisionSource::Model,
            })
        }
        DecisionRequest::YesNo { .. } => Some(Decision {
            kind: req.kind().into(),
            label: None,
            yes: Some(obj.get("yes")?.as_bool()?),
            p: None,
            confidence,
            source: DecisionSource::Model,
        }),
        DecisionRequest::Probability { .. } => Some(Decision {
            kind: req.kind().into(),
            label: None,
            yes: None,
            p: Some(clamp01(obj.get("p")?.as_f64()?)),
            confidence,
            source: DecisionSource::Model,
        }),
    }
}

/// The deterministic fallback (§9.3): first label/option, `yes: false`,
/// `p: 0.5`, always `confidence: 0` and `source: "local"`.
pub fn local_fallback(req: &DecisionRequest) -> Decision {
    let (label, yes, p) = match req {
        DecisionRequest::Classify { labels, .. } => (Some(labels.first().cloned().unwrap_or_default()), None, None),
        DecisionRequest::Route { options, .. } => (Some(options.first().cloned().unwrap_or_default()), None, None),
        DecisionRequest::YesNo { .. } => (None, Some(false), None),
        DecisionRequest::Probability { .. } => (None, None, Some(0.5)),
    };
    Decision {
        kind: req.kind().into(),
        label,
        yes,
        p,
        confidence: 0.0,
        source: DecisionSource::Local,
    }
}

/// Extract a JSON object from a model reply: direct parse first, then the
/// span between the first `{` and the last `}` (fences and prose around a
/// clean object are tolerated; anything else is a failure).
fn extract_json(raw: &str) -> Option<serde_json::Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return Some(v);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end < start {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(&trimmed[start..=end]).ok()
}

fn clamp01(v: f64) -> f64 {
    v.clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn classify() -> DecisionRequest {
        DecisionRequest::Classify {
            labels: vec!["sleep".into(), "tidy".into()],
            context: "it is late".into(),
        }
    }

    #[test]
    fn request_parse_rejects_malformed() {
        assert!(DecisionRequest::from_json(&json!({})).is_err());
        assert!(DecisionRequest::from_json(&json!({ "kind": "nope" })).is_err());
        assert!(DecisionRequest::from_json(&json!({ "kind": "classify", "labels": [], "context": "c" })).is_err());
        assert!(DecisionRequest::from_json(&json!({ "kind": "classify", "labels": ["a"], "context": 3 })).is_err());
        let ok = DecisionRequest::from_json(
            &json!({ "kind": "route", "options": ["a", "b"], "context": "c" }),
        )
        .unwrap();
        assert_eq!(ok.kind(), "route");
    }

    #[test]
    fn parse_accepts_strict_and_fenced_json() {
        let d = parse_decision(&classify(), r#"{"label": "sleep", "confidence": 0.9}"#).unwrap();
        assert_eq!(d.label.as_deref(), Some("sleep"));
        assert_eq!(d.source, DecisionSource::Model);
        assert_eq!(d.confidence, 0.9);

        let fenced = "```json\n{\"label\": \"tidy\", \"confidence\": 2}\n```";
        let d = parse_decision(&classify(), fenced).unwrap();
        assert_eq!(d.label.as_deref(), Some("tidy"));
        // Clamped into 0..1.
        assert_eq!(d.confidence, 1.0);
    }

    #[test]
    fn parse_rejects_invalid_shapes_and_labels() {
        assert!(parse_decision(&classify(), "the answer is sleep").is_none());
        assert!(parse_decision(&classify(), r#"{"label": "run", "confidence": 0.5}"#).is_none());
        assert!(parse_decision(&classify(), r#"{"confidence": 0.5}"#).is_none());
        assert!(parse_decision(&classify(), r#"{"label": "sleep"}"#).is_none());
        let yes = DecisionRequest::YesNo { question: "q".into(), context: "c".into() };
        assert!(parse_decision(&yes, r#"{"yes": "true", "confidence": 1}"#).is_none());
        let prob = DecisionRequest::Probability { statement: "s".into(), context: "c".into() };
        let d = parse_decision(&prob, r#"{"p": -1, "confidence": 0.5}"#).unwrap();
        assert_eq!(d.p, Some(0.0), "p clamps into 0..1");
    }

    #[test]
    fn local_fallback_is_deterministic_and_distrustable() {
        let d = local_fallback(&classify());
        assert_eq!(d.label.as_deref(), Some("sleep"), "first label wins");
        assert_eq!(d.confidence, 0.0);
        assert_eq!(d.source, DecisionSource::Local);

        let yes = local_fallback(&DecisionRequest::YesNo {
            question: "q".into(),
            context: "c".into(),
        });
        assert_eq!(yes.yes, Some(false));

        let prob = local_fallback(&DecisionRequest::Probability {
            statement: "s".into(),
            context: "c".into(),
        });
        assert_eq!(prob.p, Some(0.5));
    }
}
