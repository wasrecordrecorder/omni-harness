use crate::llm::capabilities::CapabilityRegistry;
use crate::llm::oauth_accounts;
use crate::llm::request_compat::{ChatRequest, ContentPart, MessageContent};
use crate::llm::{get_thought_sig, save_thought_sig, LlmError, StreamEvent, TokenUsage};
use futures_util::StreamExt;
use std::collections::{HashMap, HashSet};

fn clean_schema_for_antigravity(val: &serde_json::Value) -> serde_json::Value {
    const UNSUPPORTED: &[&str] = &[
        "patternProperties",
        "additionalProperties",
        "$schema",
        "$id",
        "$ref",
        "$defs",
        "definitions",
        "examples",
        "minLength",
        "maxLength",
        "minimum",
        "maximum",
        "multipleOf",
        "pattern",
        "format",
        "minItems",
        "maxItems",
        "uniqueItems",
        "minProperties",
        "maxProperties",
    ];
    match val {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if k == "properties" {
                    if let serde_json::Value::Object(props_map) = v {
                        let mut cleaned_props = serde_json::Map::new();
                        for (pk, pv) in props_map {
                            cleaned_props.insert(pk.clone(), clean_schema_for_antigravity(pv));
                        }
                        out.insert(k.clone(), serde_json::Value::Object(cleaned_props));
                    }
                    continue;
                }
                if UNSUPPORTED.contains(&k.as_str()) {
                    continue;
                }
                if (k == "anyOf" || k == "oneOf") && v.is_array() {
                    if let Some(first) = v.as_array().and_then(|a| a.first()) {
                        if let serde_json::Value::Object(sub) = clean_schema_for_antigravity(first) {
                            for (sk, sv) in sub {
                                out.entry(sk).or_insert(sv);
                            }
                            continue;
                        }
                    }
                }
                out.insert(k.clone(), clean_schema_for_antigravity(v));
            }
            if let Some(serde_json::Value::Array(req_arr)) = out.get("required").cloned() {
                let prop_keys: std::collections::HashSet<String> = out
                    .get("properties")
                    .and_then(|p| p.as_object())
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default();
                let filtered: Vec<serde_json::Value> = req_arr
                    .into_iter()
                    .filter(|item| item.as_str().map(|s| prop_keys.contains(s)).unwrap_or(false))
                    .collect();
                if filtered.is_empty() {
                    out.remove("required");
                } else {
                    out.insert("required".to_string(), serde_json::Value::Array(filtered));
                }
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(clean_schema_for_antigravity).collect())
        }
        other => other.clone(),
    }
}

fn is_location_not_eligible(status: u16, text: &str) -> bool {
    (status == 403 || status == 400)
        && (text.contains("LOCATION_NOT_ELIGIBLE")
            || text.contains("location is not eligible")
            || text.contains("User location is not supported")
            || text.contains("Detected location: BY")
            || text.contains("Detected location: RU"))
}

fn parse_retry_delay_ms(retry_after_hdr: Option<&str>, body: &str) -> Option<u64> {
    if let Some(ra) = retry_after_hdr {
        if let Ok(secs) = ra.trim().parse::<f64>() {
            if secs.is_finite() && secs > 0.0 {
                return Some((secs * 1000.0).round() as u64);
            }
        }
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(body) {
        let err_v = val.get("error").unwrap_or(&val);
        if let Some(details) = err_v.get("details").and_then(|d| d.as_array()) {
            for d in details {
                if let Some(raw_delay) = d.get("retryDelay").and_then(|v| v.as_str()) {
                    let s = raw_delay.trim().trim_end_matches('s');
                    if let Ok(secs) = s.parse::<f64>() {
                        if secs.is_finite() && secs > 0.0 {
                            return Some((secs * 1000.0).round() as u64);
                        }
                    }
                }
            }
        }
    }
    None
}

fn is_transient_retryable_body(status: u16, body: &str) -> bool {
    if matches!(status, 500 | 502 | 503 | 504) {
        return true;
    }
    body.contains("MODEL_CAPACITY_EXHAUSTED")
        || body.contains("PREFILL_QUEUE_OVERLOADED")
        || body.contains("PREFILL_QUEUE_PREEMPTED")
        || body.contains("OVERLOADED_TOO_MANY_RETRIES")
        || body.contains("THROTTLED_TASK_LIMIT")
        || body.contains("TPU_EXECUTE_ERROR")
        || body.contains("DECODE_PREEMPTED")
}

fn compute_antigravity_request_id(model: &str, session_id: &str, attempt: u32) -> String {
    let ts_ms = chrono::Utc::now().timestamp_millis();
    format!("{}/{}/{}/{}/{}", model, session_id, ts_ms, "1", attempt)
}

fn derive_conversation_key(request: &ChatRequest) -> String {
    if let Some(ref k) = request.prompt_cache_key {
        let trimmed = k.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let mut seed = String::new();
    for m in request.messages.iter().take(3) {
        seed.push_str(&m.role);
        seed.push(':');
        let txt = m.content.as_text_lossy();
        seed.extend(txt.chars().take(120));
        seed.push('\n');
    }
    oauth_accounts::antigravity_session_id(&seed)
}

pub async fn stream_antigravity(
    client: &reqwest::Client,
    caps_registry: &CapabilityRegistry,
    request: ChatRequest,
    sender: tokio::sync::mpsc::Sender<StreamEvent>,
) -> Result<(), LlmError> {
    let model_clean = request.model.strip_prefix("models/").unwrap_or(&request.model).to_string();
    let caps = caps_registry.get(&request.model);

    let mut system_parts: Vec<serde_json::Value> = Vec::new();
    let mut contents: Vec<serde_json::Value> = Vec::new();
    let mut call_id_to_name: HashMap<String, String> = HashMap::new();

    for msg in &request.messages {
        if msg.role == "system" {
            let txt = msg.content.as_text_lossy();
            if !txt.trim().is_empty() {
                system_parts.push(serde_json::json!({ "text": txt }));
            }
        } else if msg.role == "assistant" {
            let mut parts: Vec<serde_json::Value> = Vec::new();
            let txt = msg.content.as_text_lossy();
            if !txt.is_empty() {
                parts.push(serde_json::json!({ "text": txt }));
            }
            if let Some(ref tcs) = msg.tool_calls {
                for tc in tcs {
                    call_id_to_name.insert(tc.id.clone(), tc.function.name.clone());
                    let parsed_args: serde_json::Value =
                        serde_json::from_str(&tc.function.arguments).unwrap_or(serde_json::json!({}));
                    let mut part_val = serde_json::json!({
                        "functionCall": {
                            "name": tc.function.name,
                            "args": parsed_args,
                        }
                    });
                    if let Some(sig) = tc.thought_signature.clone().or_else(|| get_thought_sig(&tc.id)) {
                        part_val["thoughtSignature"] = serde_json::Value::String(sig);
                    } else if !model_clean.to_ascii_lowercase().contains("claude") {
                        part_val["thoughtSignature"] = serde_json::Value::String("skip_thought_signature_validator".to_string());
                    }
                    parts.push(part_val);
                }
            }
            if !parts.is_empty() {
                contents.push(serde_json::json!({
                    "role": "model",
                    "parts": parts,
                }));
            }
        } else if msg.role == "tool" {
            let fn_name = msg
                .name
                .clone()
                .or_else(|| msg.tool_call_id.as_ref().and_then(|id| call_id_to_name.get(id).cloned()))
                .unwrap_or_else(|| "tool".to_string());
            let raw_out = msg.content.as_text_lossy();
            let parsed_out = serde_json::from_str::<serde_json::Value>(&raw_out)
                .unwrap_or_else(|_| serde_json::json!({ "result": raw_out }));
            let resp_val = match parsed_out {
                serde_json::Value::Object(_) => parsed_out,
                other => serde_json::json!({ "result": other }),
            };
            contents.push(serde_json::json!({
                "role": "user",
                "parts": [{
                    "functionResponse": {
                        "name": fn_name,
                        "response": resp_val,
                    }
                }]
            }));
        } else {
            let mut parts: Vec<serde_json::Value> = Vec::new();
            match &msg.content {
                MessageContent::Text(t) => {
                    if !t.is_empty() {
                        parts.push(serde_json::json!({ "text": t }));
                    }
                }
                MessageContent::Parts(vec_parts) => {
                    for p in vec_parts {
                        match p {
                            ContentPart::Text { text } => {
                                parts.push(serde_json::json!({ "text": text }));
                            }
                            ContentPart::ImageUrl { image_url } => {
                                if let Some(stripped) = image_url.url.strip_prefix("data:") {
                                    if let Some(semi) = stripped.find(';') {
                                        let mime = &stripped[..semi];
                                        if let Some(b64_pos) = stripped.find("base64,") {
                                            let data = &stripped[b64_pos + 7..];
                                            parts.push(serde_json::json!({
                                                "inlineData": {
                                                    "mimeType": mime,
                                                    "data": data,
                                                }
                                            }));
                                        }
                                    }
                                }
                            }
                            ContentPart::InputAudio { input_audio } => {
                                if !input_audio.data.trim().is_empty() {
                                    parts.push(serde_json::json!({
                                        "inlineData": {
                                            "mimeType": input_audio.mime_type(),
                                            "data": input_audio.data,
                                        }
                                    }));
                                }
                            }
                        }
                    }
                }
            }
            if !parts.is_empty() {
                contents.push(serde_json::json!({
                    "role": "user",
                    "parts": parts,
                }));
            }
        }
    }

    let mut merged_contents: Vec<serde_json::Value> = Vec::with_capacity(contents.len());
    for item in contents {
        let role = item.get("role").and_then(|r| r.as_str()).unwrap_or("").to_string();
        let can_merge = merged_contents
            .last()
            .and_then(|prev| prev.get("role").and_then(|r| r.as_str()))
            .map(|r| r == role)
            .unwrap_or(false);
        if can_merge {
            if let (Some(prev_parts), Some(cur_parts)) = (
                merged_contents.last_mut().and_then(|p| p.get_mut("parts")).and_then(|a| a.as_array_mut()),
                item.get("parts").and_then(|a| a.as_array()),
            ) {
                prev_parts.extend(cur_parts.iter().cloned());
                continue;
            }
        }
        merged_contents.push(item);
    }
    let contents = merged_contents;

    let mut gen_cfg = serde_json::Map::new();
    if let Some(t) = request.temperature {
        gen_cfg.insert("temperature".to_string(), serde_json::json!(t));
    }
    if let Some(p) = request.top_p {
        gen_cfg.insert("topP".to_string(), serde_json::json!(p));
    }
    if let Some(mt) = request.max_completion_tokens.or(request.max_tokens) {
        gen_cfg.insert("maxOutputTokens".to_string(), serde_json::json!(mt));
    }

    let mut model_clean = model_clean.to_string();
    let mc_low = model_clean.to_lowercase();
    if mc_low == "gemini-3.8-flash" {
        let suf = match request.reasoning_effort.as_deref() {
            Some("low") => "low",
            Some("medium") => "medium",
            _ => "high",
        };
        model_clean = format!("{}-{}", model_clean, suf);
    } else if mc_low == "gpt-oss-120b" {
        model_clean = "gpt-oss-120b-medium".to_string();
    }
    let m_low = model_clean.to_lowercase();
    let is_gpt_oss = m_low.contains("gpt-oss");
    let is_claude = m_low.contains("claude");
    let reasoning_in_cooldown = caps_registry.is_reasoning_in_cooldown("antigravity", &request.model);
    let eff_budget = request.thinking_budget.or_else(|| {
        match request.reasoning_effort.as_deref().map(|s| s.to_ascii_lowercase()).as_deref() {
            Some("low") => Some(2048),
            Some("medium") | Some("med") => Some(8192),
            Some("high") | Some("max") => Some(16384),
            _ => None,
        }
    });
    if !reasoning_in_cooldown {
        if let Some(budget) = eff_budget {
            if is_gpt_oss {
            } else if (m_low.contains("gemini-3") || m_low.contains("gemini-4")) && !is_claude {
                let lvl = match request.reasoning_effort.as_deref() {
                    Some("low") => "LOW",
                    Some("medium") => "MEDIUM",
                    _ => "HIGH",
                };
                gen_cfg.insert(
                    "thinkingConfig".to_string(),
                    serde_json::json!({
                        "includeThoughts": true,
                        "thinkingLevel": lvl,
                    }),
                );
            } else if caps.supports_reasoning || m_low.contains("2.5") || m_low.contains("thinking") || is_claude {
                let cur_max = gen_cfg
                    .get("maxOutputTokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                let min_required = budget.saturating_add(4096);
                if cur_max <= budget {
                    let target_max = budget.saturating_add(8192).max(min_required).min(64000);
                    gen_cfg.insert("maxOutputTokens".to_string(), serde_json::json!(target_max));
                }
                if is_claude {
                    gen_cfg.remove("temperature");
                    gen_cfg.remove("topP");
                }
                gen_cfg.insert(
                    "thinkingConfig".to_string(),
                    serde_json::json!({
                        "includeThoughts": true,
                        "thinkingBudget": budget,
                    }),
                );
            }
        }
    }

    let mut inner_req = serde_json::json!({
        "contents": contents,
        "generationConfig": serde_json::Value::Object(gen_cfg),
        "safetySettings": [
            { "category": "HARM_CATEGORY_HARASSMENT", "threshold": "BLOCK_NONE" },
            { "category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "BLOCK_NONE" },
            { "category": "HARM_CATEGORY_SEXUALLY_EXPLICIT", "threshold": "BLOCK_NONE" },
            { "category": "HARM_CATEGORY_DANGEROUS_CONTENT", "threshold": "BLOCK_NONE" },
            { "category": "HARM_CATEGORY_CIVIC_INTEGRITY", "threshold": "BLOCK_NONE" }
        ],
    });
    if !system_parts.is_empty() {
        inner_req["systemInstruction"] = serde_json::json!({ "role": "user", "parts": system_parts });
    }
    let conv_key = derive_conversation_key(&request);
    if let Some(ref tools) = request.tools {
        if !tools.is_empty() {
            let decls: Vec<serde_json::Value> = tools
                .iter()
                .map(|t| {
                    let mut cleaned = clean_schema_for_antigravity(&t.function.parameters);
                    if let serde_json::Value::Object(ref mut obj) = cleaned {
                        obj.entry("type".to_string()).or_insert(serde_json::json!("object"));
                    }
                    serde_json::json!({
                        "name": t.function.name,
                        "description": t.function.description,
                        "parameters": cleaned,
                    })
                })
                .collect();
            inner_req["tools"] = serde_json::json!([{ "functionDeclarations": decls }]);
            if let Some(ref tc) = request.tool_choice {
                let mode = match tc.as_str().map(|s| s.to_ascii_lowercase()).as_deref() {
                    Some("required") | Some("any") => Some("ANY"),
                    Some("none") => Some("NONE"),
                    Some("auto") => Some("AUTO"),
                    _ => None,
                };
                if let Some(m) = mode {
                    inner_req["toolConfig"] = serde_json::json!({
                        "functionCallingConfig": { "mode": m }
                    });
                }
            }
        }
    }

    let target_url = "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse";
    let mut excluded_ids = HashSet::new();
    let mut last_err: Option<LlmError> = None;
    let mut fresh_client_override: Option<reqwest::Client> = None;
    let mut last_tried_acc_id: Option<String> = None;
    let mut same_acc_retries: u32 = 0;
    let max_attempts = 8u32;

    for attempt in 1..=max_attempts {
        let mut acc = match oauth_accounts::acquire_valid_account_for_model(client, "antigravity", &excluded_ids, Some(&model_clean)).await {
            Ok(a) => a,
            Err(e) => {
                return Err(last_err.unwrap_or(LlmError::ProviderError { status: 401, message: e }));
            }
        };
        let switched_account = last_tried_acc_id.as_deref().map(|prev| prev != acc.id).unwrap_or(false);
        if switched_account {
            same_acc_retries = 0;
            let min_gap_ms = {
                use rand::Rng;
                rand::thread_rng().gen_range(16_000..=28_000)
            };
            let wait_ms = oauth_accounts::antigravity_switch_pacing_wait_ms(&acc.id, min_gap_ms);
            if wait_ms > 0 {
                let _ = sender
                    .send(StreamEvent::RetryNotice {
                        reason: format!("Switching Antigravity account to {} in {}s...", acc.email, (wait_ms + 999) / 1000),
                        attempt,
                        model: request.model.clone(),
                    })
                    .await;
                tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
            }
        }
        last_tried_acc_id = Some(acc.id.clone());

        let acc_proxy_client = oauth_accounts::client_for_account(&acc);
        if switched_account && acc_proxy_client.is_none() {
            fresh_client_override = crate::build_http_client(None, None, None).ok();
        }
        let effective_client = acc_proxy_client
            .clone()
            .or_else(|| fresh_client_override.clone())
            .unwrap_or_else(|| client.clone());

        let project_id = match acc.project_id.clone() {
            Some(p) if !p.trim().is_empty() => p,
            _ => {
                let pid = oauth_accounts::fetch_antigravity_project_id(&effective_client, &acc.access_token).await;
                if !pid.is_empty() {
                    acc.project_id = Some(pid.clone());
                    let acc_to_save = acc.clone();
                    tokio::spawn(async move {
                        let _ = oauth_accounts::upsert_account(acc_to_save).await;
                    });
                }
                pid
            }
        };

        let turn_session = oauth_accounts::antigravity_session_id(&format!("{}:{}", conv_key, acc.id));
        let mut inner_req_copy = inner_req.clone();
        inner_req_copy["sessionId"] = serde_json::json!(&turn_session);

        let user_prompt_id = uuid::Uuid::new_v4().to_string();
        let req_id = compute_antigravity_request_id(&model_clean, &turn_session, attempt);
        let envelope = serde_json::json!({
            "project": project_id,
            "model": model_clean,
            "request": inner_req_copy,
            "userPromptId": user_prompt_id,
            "requestType": "agent",
            "userAgent": "antigravity",
            "requestId": req_id,
        });

        oauth_accounts::record_antigravity_active_account(&acc.id);
        crate::logger::info("Antigravity", &format!("POST {} model={} account={} project={}", target_url, model_clean, acc.email, project_id));
        let response = match effective_client
            .post(target_url)
            .bearer_auth(&acc.access_token)
            .header("Content-Type", "application/json")
            .header("User-Agent", oauth_accounts::antigravity_hub_ua())
            .json(&envelope)
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => {
                let detailed = crate::error::format_reqwest_error(&err);
                crate::logger::error(
                    "Antigravity",
                    &format!("Request failed (attempt {}/{}, account={}): {}", attempt, max_attempts, acc.email, detailed),
                );
                if acc_proxy_client.is_none() {
                    fresh_client_override = crate::build_http_client(None, None, None).ok();
                }
                if attempt == max_attempts {
                    return Err(LlmError::Network(err));
                }
                same_acc_retries += 1;
                if same_acc_retries > 2 {
                    excluded_ids.insert(acc.id.clone());
                }
                let backoff_ms = {
                    use rand::Rng;
                    rand::thread_rng().gen_range(1800..=4200)
                };
                let _ = sender
                    .send(StreamEvent::RetryNotice {
                        reason: format!("Antigravity connection retry ({}): {}", acc.email, detailed),
                        attempt,
                        model: request.model.clone(),
                    })
                    .await;
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                continue;
            }
        };

        let status = response.status();
        if status.as_u16() == 401 {
            if let Ok(refreshed) = oauth_accounts::force_refresh_account(&effective_client, &acc.id).await {
                acc = refreshed;
                tokio::time::sleep(std::time::Duration::from_millis(650)).await;
                let mut retry_inner = inner_req.clone();
                retry_inner["sessionId"] = serde_json::json!(&turn_session);
                let retry_envelope = serde_json::json!({
                    "project": project_id,
                    "model": model_clean,
                    "request": retry_inner,
                    "userPromptId": uuid::Uuid::new_v4().to_string(),
                    "requestType": "agent",
                    "userAgent": "antigravity",
                    "requestId": compute_antigravity_request_id(&model_clean, &turn_session, attempt),
                });
                if let Ok(r2) = effective_client
                    .post(target_url)
                    .bearer_auth(&acc.access_token)
                    .header("Content-Type", "application/json")
                    .header("User-Agent", oauth_accounts::antigravity_hub_ua())
                    .json(&retry_envelope)
                    .send()
                    .await
                {
                    if r2.status().is_success() {
                        return parse_antigravity_sse(r2, sender).await;
                    }
                }
            }
            let msg_401 = format!("Antigravity authentication failed (401) for {}", acc.email);
            oauth_accounts::mark_account_cooldown(&acc.id, 300, &msg_401).await;
            excluded_ids.insert(acc.id.clone());
            last_err = Some(LlmError::ProviderError {
                status: 401,
                message: msg_401.clone(),
            });
            if attempt == max_attempts {
                return Err(LlmError::ProviderError {
                    status: 401,
                    message: msg_401,
                });
            }
            let wait_secs = {
                use rand::Rng;
                rand::thread_rng().gen_range(8..=18)
            };
            let _ = sender
                .send(StreamEvent::RetryNotice {
                    reason: format!("Antigravity auth failed (401, {}): switching account in {}s...", acc.email, wait_secs),
                    attempt,
                    model: request.model.clone(),
                })
                .await;
            tokio::time::sleep(std::time::Duration::from_secs(wait_secs)).await;
            continue;
        }

        if status.is_success() {
            match parse_antigravity_sse(response, sender.clone()).await {
                Ok(()) => return Ok(()),
                Err(LlmError::ProviderError { status: scode, message: smsg }) => {
                    if is_location_not_eligible(scode, &smsg) {
                        return Err(LlmError::ProviderError {
                            status: 403,
                            message: "Antigravity geographic restriction: Detected location is not supported (LOCATION_NOT_ELIGIBLE). Ensure your VPN or Proxy (v2RayTun/Incy) is active and routing Google traffic through a supported region.".to_string(),
                        });
                    }
                    let is_tos = oauth_accounts::is_tos_or_disabled_error(&smsg);
                    let is_rate_limit = scode == 429
                        || smsg.contains("RESOURCE_EXHAUSTED")
                        || smsg.to_ascii_lowercase().contains("quota")
                        || smsg.to_ascii_lowercase().contains("rate limit");
                    let is_transient = !is_tos && is_transient_retryable_body(scode, &smsg);
                    let parsed_delay_ms = parse_retry_delay_ms(None, &smsg);

                    if is_transient && same_acc_retries < 2 && attempt < max_attempts {
                        same_acc_retries += 1;
                        let delay_ms = parsed_delay_ms.unwrap_or_else(|| {
                            use rand::Rng;
                            if same_acc_retries == 1 {
                                rand::thread_rng().gen_range(2500..=5500)
                            } else {
                                rand::thread_rng().gen_range(5500..=11000)
                            }
                        }).min(20_000);
                        let _ = sender
                            .send(StreamEvent::RetryNotice {
                                reason: format!("Antigravity transient {} ({}): retrying in {}s...", scode, acc.email, (delay_ms + 999) / 1000),
                                attempt,
                                model: request.model.clone(),
                            })
                            .await;
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        continue;
                    }

                    let cd = if is_tos {
                        86400
                    } else if is_rate_limit {
                        parsed_delay_ms.map(|ms| (ms / 1000).max(180)).unwrap_or(300)
                    } else {
                        120
                    };
                    if is_rate_limit {
                        oauth_accounts::mark_account_quota_exhausted(&acc.id, Some(0.0), None).await;
                    }
                    oauth_accounts::mark_account_cooldown(&acc.id, cd, &smsg).await;
                    excluded_ids.insert(acc.id.clone());
                    last_err = Some(LlmError::ProviderError {
                        status: scode,
                        message: format!("{} ({})", smsg, acc.email),
                    });
                    if attempt < max_attempts && (is_rate_limit || scode >= 500 || scode == 403) {
                        let acc_cnt = oauth_accounts::list_accounts(Some("antigravity")).await.into_iter().filter(|a| a.enabled).count();
                        let delay_secs = {
                            use rand::Rng;
                            if is_tos {
                                rand::thread_rng().gen_range(25..=52)
                            } else if is_rate_limit {
                                rand::thread_rng().gen_range(18..=38)
                            } else {
                                rand::thread_rng().gen_range(10..=22)
                            }
                        };
                        let reason = if acc_cnt > 1 {
                            format!("Antigravity {} ({}): switching account in {}s...", scode, acc.email, delay_secs)
                        } else {
                            format!("Antigravity {} ({}): retrying in {}s...", scode, acc.email, delay_secs)
                        };
                        let _ = sender
                            .send(StreamEvent::RetryNotice {
                                reason,
                                attempt,
                                model: request.model.clone(),
                            })
                            .await;
                        tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
                        continue;
                    }
                    return Err(LlmError::ProviderError {
                        status: scode,
                        message: smsg,
                    });
                }
                Err(LlmError::Network(e)) => {
                    let detailed = crate::error::format_reqwest_error(&e);
                    crate::logger::error(
                        "Antigravity",
                        &format!("Stream network error (attempt {}/{}, account={}): {}", attempt, max_attempts, acc.email, detailed),
                    );
                    if acc_proxy_client.is_none() {
                        fresh_client_override = crate::build_http_client(None, None, None).ok();
                    }
                    if attempt < max_attempts {
                        same_acc_retries += 1;
                        if same_acc_retries > 2 {
                            excluded_ids.insert(acc.id.clone());
                        }
                        let delay_ms = {
                            use rand::Rng;
                            rand::thread_rng().gen_range(2000..=4500)
                        };
                        let _ = sender
                            .send(StreamEvent::RetryNotice {
                                reason: format!("Stream network error, retrying: {}", detailed),
                                attempt,
                                model: request.model.clone(),
                            })
                            .await;
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        continue;
                    }
                    return Err(LlmError::Network(e));
                }
                Err(e) => return Err(e),
            }
        }

        let code = status.as_u16();
        let retry_after_hdr = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let err_body = response.text().await.unwrap_or_default();
        crate::logger::record_http("Antigravity", "POST", target_url, code, &err_body);

        if is_location_not_eligible(code, &err_body) {
            return Err(LlmError::ProviderError {
                status: 403,
                message: "Antigravity geographic restriction: Detected location is not supported (LOCATION_NOT_ELIGIBLE). Ensure your VPN or Proxy (v2RayTun/Incy) is active and routing Google traffic through a supported region.".to_string(),
            });
        }

        let is_tos_banned = oauth_accounts::is_tos_or_disabled_error(&err_body);
        let is_rate_limit = code == 429
            || err_body.contains("RESOURCE_EXHAUSTED")
            || err_body.to_ascii_lowercase().contains("quota")
            || err_body.to_ascii_lowercase().contains("rate limit");
        let parsed_delay_ms = parse_retry_delay_ms(retry_after_hdr.as_deref(), &err_body);
        let is_transient = !is_tos_banned && (is_transient_retryable_body(code, &err_body)
            || (code == 429 && parsed_delay_ms.map(|ms| ms <= 15_000).unwrap_or(false)));

        if is_transient && same_acc_retries < 2 && attempt < max_attempts {
            same_acc_retries += 1;
            let delay_ms = parsed_delay_ms.map(|ms| ms + 1200).unwrap_or_else(|| {
                use rand::Rng;
                if same_acc_retries == 1 {
                    rand::thread_rng().gen_range(2500..=5500)
                } else {
                    rand::thread_rng().gen_range(5500..=11000)
                }
            }).min(20_000);
            let _ = sender
                .send(StreamEvent::RetryNotice {
                    reason: format!("Antigravity HTTP {} ({}): retrying in {}s...", code, acc.email, (delay_ms + 999) / 1000),
                    attempt,
                    model: request.model.clone(),
                })
                .await;
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            continue;
        }

        let cooldown = if is_tos_banned {
            86400
        } else if is_rate_limit {
            parsed_delay_ms.map(|ms| (ms / 1000).max(180)).unwrap_or(300)
        } else if code == 403 {
            600
        } else {
            120
        };
        if is_rate_limit {
            oauth_accounts::mark_account_quota_exhausted(&acc.id, Some(0.0), None).await;
        }
        let clean_err = format!("HTTP {}: {}", code, crate::error::extract_api_error_message(&err_body));
        oauth_accounts::mark_account_cooldown(&acc.id, cooldown, &clean_err).await;
        excluded_ids.insert(acc.id.clone());
        last_err = Some(LlmError::ProviderError {
            status: code,
            message: format!("{} ({})", err_body, acc.email),
        });

        if attempt < max_attempts && (is_rate_limit || code >= 500 || code == 403) {
            let acc_cnt = oauth_accounts::list_accounts(Some("antigravity")).await.into_iter().filter(|a| a.enabled).count();
            let delay_secs = {
                use rand::Rng;
                if is_tos_banned {
                    rand::thread_rng().gen_range(25..=52)
                } else if is_rate_limit || code == 403 {
                    rand::thread_rng().gen_range(18..=38)
                } else {
                    rand::thread_rng().gen_range(10..=22)
                }
            };
            let reason = if acc_cnt > 1 {
                format!("Antigravity {} ({}): switching account in {}s...", code, acc.email, delay_secs)
            } else {
                format!("Antigravity {} ({}): retrying in {}s...", code, acc.email, delay_secs)
            };
            let _ = sender
                .send(StreamEvent::RetryNotice {
                    reason,
                    attempt,
                    model: request.model.clone(),
                })
                .await;
            tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
            continue;
        }

        crate::logger::error_with_trace("Antigravity", &format!("HTTP {} for model {}: {}", code, model_clean, err_body));
        return Err(LlmError::ProviderError {
            status: code,
            message: err_body,
        });
    }

    Err(LlmError::ProviderError {
        status: 429,
        message: "All Antigravity accounts exhausted or rate-limited.".to_string(),
    })
}

async fn parse_antigravity_sse(
    response: reqwest::Response,
    sender: tokio::sync::mpsc::Sender<StreamEvent>,
) -> Result<(), LlmError> {
    let mut byte_stream = response.bytes_stream();
    let mut raw_buf: Vec<u8> = Vec::new();
    let mut line_buffer = String::new();
    let mut token_usage: Option<TokenUsage> = None;
    let mut finish_reason: Option<String> = None;
    let mut tool_idx: usize = 0;
    let mut last_thought_sig: Option<String> = None;

    while let Some(chunk_res) = byte_stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => return Err(LlmError::Network(e)),
        };
        raw_buf.extend_from_slice(&chunk);
        crate::llm::drain_valid_utf8(&mut raw_buf, &mut line_buffer);

        while let Some(pos) = line_buffer.find('\n') {
            let line = line_buffer[..pos].trim_end_matches('\r').to_string();
            line_buffer = line_buffer[pos + 1..].to_string();
            let trimmed = line.trim();
            if !trimmed.starts_with("data:") {
                continue;
            }
            let payload_str = trimmed.trim_start_matches("data:").trim();
            if payload_str.is_empty() || payload_str == "[DONE]" {
                continue;
            }
            let Ok(outer) = serde_json::from_str::<serde_json::Value>(payload_str) else {
                continue;
            };
            let v = outer.get("response").unwrap_or(&outer);
            if let Some(err_obj) = outer.get("error").or_else(|| v.get("error")).filter(|e| !e.is_null()) {
                let code = err_obj
                    .get("code")
                    .and_then(|c| c.as_u64())
                    .map(|n| n as u16)
                    .unwrap_or(500);
                let msg = err_obj
                    .get("message")
                    .and_then(|m| m.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| err_obj.to_string());
                if tool_idx == 0 {
                    return Err(LlmError::ProviderError {
                        status: code,
                        message: msg,
                    });
                }
                let _ = sender.send(StreamEvent::Error { error: msg.clone() }).await;
                return Err(LlmError::ProviderError {
                    status: code,
                    message: msg,
                });
            }

            if let Some(usage) = v.get("usageMetadata") {
                let prompt = usage.get("promptTokenCount").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                let cached = usage.get("cachedContentTokenCount").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                let comp = usage.get("candidatesTokenCount").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                let thoughts = usage.get("thoughtsTokenCount").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                token_usage = Some(TokenUsage {
                    prompt_tokens: prompt,
                    completion_tokens: comp + thoughts,
                    total_tokens: prompt + comp + thoughts,
                    cached_tokens: cached,
                    cache_read_input_tokens: cached,
                    cache_creation_input_tokens: 0,
                });
            }

            if let Some(cands) = v.get("candidates").and_then(|c| c.as_array()) {
                for cand in cands {
                    if let Some(sig) = cand
                        .get("thoughtSignature")
                        .or_else(|| cand.get("thought_signature"))
                        .and_then(|s| s.as_str())
                    {
                        last_thought_sig = Some(sig.to_string());
                    }
                    if let Some(fr) = cand.get("finishReason").and_then(|f| f.as_str()) {
                        finish_reason = Some(fr.to_string());
                    }
                    if let Some(parts) = cand.get("content").and_then(|c| c.get("parts")).and_then(|p| p.as_array()) {
                        for part in parts {
                            if let Some(sig) = part
                                .get("thoughtSignature")
                                .or_else(|| part.get("thought_signature"))
                                .and_then(|s| s.as_str())
                            {
                                last_thought_sig = Some(sig.to_string());
                            }
                            let is_thought = part.get("thought").and_then(|b| b.as_bool()).unwrap_or(false);
                            if let Some(txt) = part.get("text").and_then(|t| t.as_str()) {
                                if !txt.is_empty() {
                                    if is_thought {
                                        let _ = sender
                                            .send(StreamEvent::ReasoningDelta {
                                                delta: txt.to_string(),
                                            })
                                            .await;
                                    } else {
                                        let _ = sender
                                            .send(StreamEvent::ContentDelta {
                                                delta: txt.to_string(),
                                            })
                                            .await;
                                    }
                                }
                            }
                            if let Some(fc) = part.get("functionCall") {
                                if let Some(fname) = fc.get("name").and_then(|n| n.as_str()) {
                                    let call_id = format!("ag_call_{}", uuid::Uuid::new_v4().simple());
                                    let sig_opt = part
                                        .get("thoughtSignature")
                                        .or_else(|| fc.get("thoughtSignature"))
                                        .or_else(|| part.get("thought_signature"))
                                        .or_else(|| fc.get("thought_signature"))
                                        .and_then(|s| s.as_str())
                                        .map(|s| s.to_string())
                                        .or_else(|| last_thought_sig.clone());
                                    if let Some(sig) = sig_opt {
                                        save_thought_sig(&call_id, sig);
                                    }
                                    let args_str = fc
                                        .get("args")
                                        .map(|a| a.to_string())
                                        .unwrap_or_else(|| "{}".to_string());
                                    let _ = sender
                                        .send(StreamEvent::ToolCallComplete {
                                            index: tool_idx,
                                            id: call_id,
                                            name: fname.to_string(),
                                            arguments: args_str,
                                        })
                                        .await;
                                    tool_idx += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if finish_reason.is_none() {
        return Err(LlmError::StreamError("Stream ended before the provider confirmed completion".into()));
    }
    let _ = sender
        .send(StreamEvent::Finish {
            finish_reason,
            usage: token_usage,
        })
        .await;
    Ok(())
}


pub async fn generate_antigravity_image(
    client: &reqwest::Client,
    requested_model: Option<&str>,
    prompt: &str,
    aspect_ratio: Option<&str>,
) -> Result<(String, Vec<u8>, String), String> {
    use base64::Engine;
    let mut chosen_model = requested_model
        .map(|m| m.trim().strip_prefix("models/").unwrap_or(m.trim()).to_string())
        .filter(|m| !m.is_empty());

    if chosen_model.is_none() {
        if let Ok(models) = oauth_accounts::fetch_antigravity_models(client).await {
            if let Some(found) = models
                .iter()
                .find(|m| m.get("supportsImageGen").and_then(|v| v.as_bool()).unwrap_or(false))
                .and_then(|m| m.get("id").and_then(|v| v.as_str()))
            {
                chosen_model = Some(found.to_string());
            }
        }
    }
    let model_id = chosen_model.unwrap_or_else(|| "gemini-3-pro-image".to_string());
    let excluded = HashSet::new();
    let acc = oauth_accounts::acquire_valid_account(client, "antigravity", &excluded).await?;
    let effective_client = oauth_accounts::client_for_account(&acc).unwrap_or_else(|| client.clone());
    let project_id = match acc.project_id.clone() {
        Some(p) if !p.trim().is_empty() => p,
        _ => oauth_accounts::fetch_antigravity_project_id(&effective_client, &acc.access_token).await,
    };

    let mut gen_cfg = serde_json::json!({
        "responseModalities": ["TEXT", "IMAGE"]
    });
    if let Some(ar) = aspect_ratio.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        gen_cfg["imageConfig"] = serde_json::json!({ "aspectRatio": ar });
    }

    let session_id = oauth_accounts::antigravity_session_id(&format!("img:{}:{}", acc.id, prompt));
    let envelope = serde_json::json!({
        "project": &project_id,
        "model": model_id,
        "request": {
            "contents": [{
                "role": "user",
                "parts": [{ "text": prompt }]
            }],
            "generationConfig": gen_cfg,
            "sessionId": &session_id
        },
        "userPromptId": uuid::Uuid::new_v4().to_string(),
        "requestType": "agent",
        "userAgent": "antigravity",
        "requestId": compute_antigravity_request_id(&model_id, &session_id, 1),
    });

    let url = "https://daily-cloudcode-pa.googleapis.com/v1internal:generateContent";
    crate::logger::info("AntigravityImage", &format!("Generating image with model={} account={}", model_id, acc.email));
    oauth_accounts::record_antigravity_active_account(&acc.id);
    let resp = effective_client
        .post(url)
        .bearer_auth(&acc.access_token)
        .header("Content-Type", "application/json")
        .header("User-Agent", oauth_accounts::antigravity_hub_ua())
        .json(&envelope)
        .send()
        .await
        .map_err(|e| {
            let detailed = crate::error::format_reqwest_error(&e);
            crate::logger::error("AntigravityImage", &format!("Request failed ({}): {}", acc.email, detailed));
            detailed
        })?;

    let status = resp.status().as_u16();
    let body_text = resp.text().await.map_err(|e| crate::error::format_reqwest_error(&e))?;
    let body_preview: String = body_text.chars().take(300).collect();
    crate::logger::record_http("AntigravityImage", "POST", url, status, &body_preview);
    if !(200..300).contains(&status) {
        crate::logger::error_with_trace("AntigravityImage", &format!("Image gen failed ({}): {}", status, body_text));
        return Err(format!("Antigravity image generation failed ({}): {}", status, body_text));
    }

    let val: serde_json::Value = serde_json::from_str(&body_text).map_err(|e| e.to_string())?;
    let root = val.get("response").unwrap_or(&val);
    if let Some(cands) = root.get("candidates").and_then(|c| c.as_array()) {
        for cand in cands {
            if let Some(parts) = cand.get("content").and_then(|c| c.get("parts")).and_then(|p| p.as_array()) {
                for part in parts {
                    if let Some(inline) = part.get("inlineData") {
                        let mime = inline.get("mimeType").and_then(|m| m.as_str()).unwrap_or("image/png").to_string();
                        if let Some(b64) = inline.get("data").and_then(|d| d.as_str()) {
                            let bytes = base64::engine::general_purpose::STANDARD
                                .decode(b64)
                                .map_err(|e| format!("Invalid image base64: {}", e))?;
                            return Ok((model_id, bytes, mime));
                        }
                    }
                }
            }
        }
    }
    Err("No image inlineData returned by Antigravity image model".to_string())
}
