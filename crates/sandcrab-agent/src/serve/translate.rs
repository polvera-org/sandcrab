use crate::engine::{Event, EventKind, TurnOutcome};
use crate::llm::Usage;
use crate::tools::ToolOutcome;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

use super::wire::*;

#[derive(Debug, PartialEq, Eq)]
pub enum InputAction {
    Prompt(String),
    Continue,
    /// The input contains only answers to calls that already exist in a live engine.
    AnswerWaiting,
}

#[derive(Debug, PartialEq)]
pub struct TranslatedInput {
    pub history: Vec<Value>,
    /// Text from system and developer items, in request order, for the model prefix.
    pub instructions: Vec<String>,
    /// A trailing run of function_call_output items, in request order. With explicit
    /// history these are also present in history, for use when no live turn owns the IDs.
    pub answers: Vec<(String, Value)>,
    pub action: InputAction,
}

/// Extract answers for live-session routing before translating explicit history. A
/// request can answer part of a live round whose other calls still need results.
pub fn trailing_tool_answers(input: &ResponseInput) -> Result<Vec<(String, Value)>, ApiError> {
    let ResponseInput::Items(items) = input else {
        return Ok(Vec::new());
    };
    let mut answers = Vec::new();
    let mut seen = HashSet::new();
    for item in items.iter().rev() {
        let InputItem::Tagged(TaggedInputItem::FunctionCallOutput {
            call_id, output, ..
        }) = item
        else {
            break;
        };
        if call_id.is_empty() || !seen.insert(call_id) {
            return Err(ApiError::invalid(
                "input",
                "trailing tool answers require distinct nonempty call IDs",
            ));
        }
        answers.push((call_id.clone(), json!(output)));
    }
    answers.reverse();
    Ok(answers)
}

pub fn translate_input(input: &ResponseInput) -> Result<TranslatedInput, ApiError> {
    let mut translated = TranslatedInput {
        history: Vec::new(),
        instructions: Vec::new(),
        answers: Vec::new(),
        action: InputAction::Continue,
    };
    let ResponseInput::Items(items) = input else {
        let ResponseInput::Text(text) = input else {
            unreachable!()
        };
        translated.action = InputAction::Prompt(text.clone());
        return Ok(translated);
    };

    translated.answers = trailing_tool_answers(input)?;
    if !translated.answers.is_empty() && translated.answers.len() == items.len() {
        translated.action = InputAction::AnswerWaiting;
        return Ok(translated);
    }

    let mut history = HistoryInput::default();
    for (index, item) in items.iter().enumerate() {
        if let Some(message) = item.message() {
            let blocks = message_blocks(&message.content)?;
            match message.role {
                MessageRole::System | MessageRole::Developer => {
                    for block in blocks {
                        let text = block["text"].as_str().ok_or_else(|| {
                            ApiError::invalid("input", "system and developer messages require text")
                        })?;
                        translated.instructions.push(text.to_owned());
                    }
                }
                MessageRole::Assistant => {
                    // An incomplete message is output a retry voided or a cancel cut
                    // short. The engine kept none of it, so neither does the history.
                    if matches!(message.status, Some(ItemStatus::Incomplete)) {
                        continue;
                    }
                    // Model providers refuse images in assistant turns.
                    if blocks.iter().any(|block| block["type"] != "text") {
                        return Err(ApiError::invalid("input", ASSISTANT_TEXT_ONLY));
                    }
                    history.finish_answered_round()?;
                    history.assistant.extend(blocks);
                }
                MessageRole::User => {
                    history.finish_round()?;
                    if index == items.len() - 1
                        && blocks.iter().all(|block| block["type"] == "text")
                    {
                        let prompt = blocks
                            .iter()
                            .filter_map(|block| block["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        translated.action = InputAction::Prompt(prompt);
                    } else {
                        push_blocks(&mut history.messages, "user", blocks);
                    }
                }
            }
            continue;
        }

        let InputItem::Tagged(item) = item else {
            unreachable!()
        };
        match item {
            TaggedInputItem::McpCall {
                id,
                name,
                arguments,
                server_label,
                output,
                error,
                status,
                ..
            } => {
                if server_label != SERVER_LABEL
                    || matches!(
                        status,
                        Some(ItemStatus::InProgress | ItemStatus::Incomplete)
                    )
                {
                    return Err(ApiError::invalid(
                        "input",
                        "an echoed mcp_call must belong to sandcrab and be finished",
                    ));
                }
                history.call(id, name, arguments)?;
                let failed = error.is_some() || matches!(status, Some(ItemStatus::Failed));
                history.answer(
                    id,
                    error.as_deref().or(output.as_deref()).unwrap_or_default(),
                    failed,
                )?;
            }
            TaggedInputItem::FunctionCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                history.call(call_id, name, arguments)?;
            }
            TaggedInputItem::FunctionCallOutput {
                call_id, output, ..
            } => {
                history.answer(call_id, output, false)?;
            }
            // OpenAI summaries and opaque encrypted content are not signed Anthropic
            // thinking blocks. They can be echoed without feeding them to the model.
            TaggedInputItem::Reasoning { .. } => {}
            TaggedInputItem::Message(_) => unreachable!(),
        }
    }
    history.finish_round()?;
    translated.history = history.messages;
    if translated.action == InputAction::Continue
        && translated
            .history
            .last()
            .is_none_or(|message| message["role"] != "user")
    {
        return Err(ApiError::invalid(
            "input",
            "input must end with a user message or tool output",
        ));
    }
    Ok(translated)
}

#[derive(Default)]
struct HistoryInput {
    messages: Vec<Value>,
    assistant: Vec<Value>,
    calls: Vec<String>,
    results: HashMap<String, Value>,
}

impl HistoryInput {
    fn call(&mut self, id: &str, name: &str, arguments: &str) -> Result<(), ApiError> {
        if id.is_empty() || self.calls.iter().any(|call| call == id) {
            return Err(ApiError::invalid(
                "input",
                "tool call IDs must be nonempty and unique within a round",
            ));
        }
        self.calls.push(id.to_owned());
        self.assistant.push(json!({
            "type": "tool_use", "id": id, "name": name, "input": arguments_object(arguments)?,
        }));
        Ok(())
    }

    fn answer(&mut self, id: &str, output: &str, failed: bool) -> Result<(), ApiError> {
        if !self.calls.iter().any(|call| call == id) || self.results.contains_key(id) {
            return Err(ApiError::invalid(
                "input",
                "a tool output must answer one call in its round",
            ));
        }
        self.results.insert(
            id.to_owned(),
            json!({
                "type": "tool_result", "tool_use_id": id, "content": output, "is_error": failed,
            }),
        );
        Ok(())
    }

    fn finish_answered_round(&mut self) -> Result<(), ApiError> {
        if !self.calls.is_empty() && self.calls.len() == self.results.len() {
            self.finish_round()?;
        }
        Ok(())
    }

    fn finish_round(&mut self) -> Result<(), ApiError> {
        if self.calls.len() != self.results.len() {
            return Err(ApiError::invalid(
                "input",
                "explicit history is missing a tool output",
            ));
        }
        push_blocks(
            &mut self.messages,
            "assistant",
            std::mem::take(&mut self.assistant),
        );
        let results = self
            .calls
            .drain(..)
            .map(|id| self.results.remove(&id).expect("every call was answered"))
            .collect();
        push_blocks(&mut self.messages, "user", results);
        Ok(())
    }
}

fn push_blocks(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut()
        && last["role"] == role
        && let Some(content) = last["content"].as_array_mut()
    {
        content.extend(blocks);
    } else {
        messages.push(json!({"role": role, "content": blocks}));
    }
}

fn message_blocks(content: &MessageContent) -> Result<Vec<Value>, ApiError> {
    match content {
        MessageContent::Text(text) => Ok(vec![json!({"type":"text","text":text})]),
        MessageContent::Parts(parts) => parts.iter().map(|part| Ok(match part {
            MessagePart::InputText { text } | MessagePart::OutputText { text, .. } => {
                json!({"type":"text","text":text})
            }
            MessagePart::InputImage { image_url, .. } => {
                let (mime, data) = image_data(image_url)?;
                json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}})
            }
        })).collect(),
    }
}

pub fn caller_tool_definitions(tools: &[ToolParam]) -> (Vec<Value>, HashSet<String>) {
    let mut names = HashSet::new();
    let definitions = tools.iter().filter_map(|tool| {
        let ToolParam::Function { name, description, parameters, .. } = tool else { return None };
        names.insert(name.clone());
        Some(json!({
            "name": name,
            "description": description.as_deref().unwrap_or_default(),
            "input_schema": parameters.clone().unwrap_or_else(|| json!({"type":"object","properties":{}})),
        }))
    }).collect();
    (definitions, names)
}

/// A response is one slice of the engine journal. Use the same response ID, model,
/// timestamp and request snapshot when replaying that slice.
pub struct ResponseTranslator {
    response: ResponseObject,
    next_sequence: u64,
    events: Vec<SseEvent>,
    attempt: Attempt,
    round: Round,
    caller_tools: HashSet<String>,
    waiting_call_ids: Vec<String>,
    sandbox_failure: Option<String>,
    usage: Usage,
    started_with_turn: bool,
    terminal: bool,
}

#[derive(Default)]
struct Round {
    expected: usize,
    seen: usize,
    sandbox: Vec<(String, usize)>,
    waiting: Vec<CallerCall>,
    committed: bool,
    ending: bool,
}

struct CallerCall {
    id: String,
    name: String,
    input: Value,
}

/// The text and reasoning items of the current model attempt. Their deltas are sent
/// as they arrive; the items stay open until the attempt is committed (completed) or
/// voided by a retry, a cancel or a failure (incomplete).
#[derive(Default)]
struct Attempt {
    items: Vec<StreamedItem>,
    /// Whether the last item still takes deltas (no block boundary since it began).
    open: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeltaKind {
    Text,
    Reasoning,
}

struct StreamedItem {
    kind: DeltaKind,
    index: usize,
    chunks: Vec<String>,
}

impl ResponseTranslator {
    pub fn new(
        response_id: impl Into<String>,
        model: impl Into<String>,
        created_at: u64,
        request: &CreateResponseRequest,
    ) -> Self {
        let mut translator = Self {
            response: ResponseObject {
                id: response_id.into(),
                object: "response",
                created_at,
                status: if request.background {
                    ResponseStatus::Queued
                } else {
                    ResponseStatus::InProgress
                },
                background: request.background,
                model: model.into(),
                output: Vec::new(),
                error: None,
                incomplete_details: None,
                usage: None,
                instructions: request.instructions.clone(),
                previous_response_id: request.previous_response_id.clone(),
                metadata: request.metadata.clone(),
                max_output_tokens: request.max_output_tokens,
                reasoning: request.reasoning.clone().unwrap_or(ReasoningParam {
                    effort: None,
                    summary: None,
                }),
                text: request.text.clone().unwrap_or(TextParam {
                    format: TextFormat::Text {},
                }),
                truncation: request
                    .truncation
                    .clone()
                    .unwrap_or_else(|| "disabled".into()),
                tools: request.tools.clone(),
                tool_choice: "auto",
                parallel_tool_calls: true,
                store: true,
                temperature: 1.0,
                top_p: 1.0,
            },
            next_sequence: 0,
            events: Vec::new(),
            attempt: Attempt::default(),
            round: Round::default(),
            caller_tools: request
                .tools
                .iter()
                .filter_map(|tool| match tool {
                    ToolParam::Function { name, .. } => Some(name.clone()),
                    ToolParam::Mcp { .. } => None,
                })
                .collect(),
            waiting_call_ids: Vec::new(),
            sandbox_failure: None,
            usage: Usage::default(),
            started_with_turn: false,
            terminal: false,
        };
        // The SDK stream helpers require response.created even for a queued snapshot.
        translator.lifecycle("response.created");
        if request.background {
            translator.lifecycle("response.queued");
        } else {
            translator.lifecycle("response.in_progress");
        }
        translator
    }

    pub fn response(&self) -> &ResponseObject {
        &self.response
    }

    pub fn is_terminal(&self) -> bool {
        self.terminal
    }

    /// Populated when the response closes at a caller-tool boundary. The engine can be
    /// resumed by submitting results for these exact IDs without issuing a new prompt.
    pub fn waiting_call_ids(&self) -> &[String] {
        &self.waiting_call_ids
    }

    /// Drain the new SSE records, including the initial records after construction.
    pub fn take_events(&mut self) -> Vec<SseEvent> {
        std::mem::take(&mut self.events)
    }

    /// Feed records in journal order, stopping when this response becomes terminal.
    pub fn push(&mut self, event: &Event) {
        if self.terminal {
            return;
        }
        match &event.kind {
            EventKind::TurnStarted { .. } => {
                self.started_with_turn = true;
                self.begin();
            }
            EventKind::BlockStarted { .. } => {
                self.model_output();
                self.attempt.open = false;
            }
            EventKind::TextDelta { text } => {
                self.model_output();
                self.delta(DeltaKind::Text, text);
            }
            EventKind::ThinkingDelta { text } => {
                self.model_output();
                self.delta(DeltaKind::Reasoning, text);
            }
            EventKind::BlockFinished { kind } => {
                self.model_output();
                self.attempt.open = false;
                if kind == "tool_use" {
                    self.round.expected += 1;
                }
            }
            EventKind::Retry { .. } => {
                // SSE has no rollback: the voided attempt's items end as incomplete and
                // the next attempt's deltas start new items.
                self.settle_model_output(ItemStatus::Incomplete);
                self.round = Round::default();
            }
            EventKind::Usage { usage, .. } => {
                self.begin();
                self.usage.add(usage);
                self.commit_model_output();
            }
            EventKind::ToolCallStarted { id, name, input } => {
                self.commit_model_output();
                self.start_sandbox_call(id, name, input);
            }
            EventKind::ToolCallWaiting { id, name, input } => {
                self.commit_model_output();
                self.round.waiting.push(CallerCall {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                });
                self.round.seen += 1;
                self.maybe_pause();
            }
            EventKind::ToolCallFinished { outcome, timing } => {
                self.commit_model_output();
                self.tool_finished(outcome, timing.is_some());
                self.maybe_pause();
            }
            EventKind::SandboxFailed { message } => self.sandbox_failure = Some(message.clone()),
            EventKind::TurnFinished { outcome, usage, .. } => {
                self.begin();
                if self.started_with_turn {
                    self.usage = *usage;
                }
                self.finish_turn(outcome);
            }
            _ => {}
        }
    }

    fn begin(&mut self) {
        if self.response.status == ResponseStatus::Queued {
            self.response.status = ResponseStatus::InProgress;
            self.lifecycle("response.in_progress");
        }
    }

    fn model_output(&mut self) {
        self.begin();
        if self.round.committed {
            self.round = Round::default();
        }
    }

    /// The engine commits a model step on Usage, before tool dispatch.
    fn commit_model_output(&mut self) {
        self.begin();
        self.settle_model_output(ItemStatus::Completed);
        self.round.committed = true;
    }

    /// Close every item of the current attempt with `status`.
    fn settle_model_output(&mut self, status: ItemStatus) {
        for item in std::mem::take(&mut self.attempt.items) {
            match item.kind {
                DeltaKind::Text => self.close_text(item, status),
                DeltaKind::Reasoning => self.close_reasoning(item, status),
            }
        }
        self.attempt.open = false;
    }

    /// Send one delta now, opening a new item at a block boundary or a change of kind.
    fn delta(&mut self, kind: DeltaKind, text: &str) {
        if !self.attempt.open
            || self
                .attempt
                .items
                .last()
                .is_none_or(|item| item.kind != kind)
        {
            let index = match kind {
                DeltaKind::Text => self.open_text(),
                DeltaKind::Reasoning => self.open_reasoning(),
            };
            self.attempt.items.push(StreamedItem {
                kind,
                index,
                chunks: Vec::new(),
            });
            self.attempt.open = true;
        }
        let item = self.attempt.items.last_mut().expect("streamed item");
        item.chunks.push(text.to_owned());
        let index = item.index;
        match kind {
            DeltaKind::Text => {
                let id = self.item_id("msg", index);
                self.emit("response.output_text.delta", json!({
                    "item_id": id, "output_index": index, "content_index": 0, "delta": text, "logprobs": [],
                }));
            }
            DeltaKind::Reasoning => {
                let id = self.item_id("rs", index);
                self.emit(
                    "response.reasoning_summary_text.delta",
                    json!({
                        "item_id": id, "output_index": index, "summary_index": 0, "delta": text,
                    }),
                );
            }
        }
    }

    fn open_text(&mut self) -> usize {
        let index = self.response.output.len();
        let id = self.item_id("msg", index);
        self.add_item(OutputItem::Message {
            id: id.clone(),
            role: "assistant",
            status: ItemStatus::InProgress,
            content: Vec::new(),
        });
        self.emit("response.content_part.added", json!({
            "item_id": id, "output_index": index, "content_index": 0, "part": OutputText::new(String::new()),
        }));
        index
    }

    fn close_text(&mut self, item: StreamedItem, status: ItemStatus) {
        let index = item.index;
        let id = self.item_id("msg", index);
        let part = OutputText::new(item.chunks.concat());
        self.emit("response.output_text.done", json!({
            "item_id": id, "output_index": index, "content_index": 0, "text": part.text, "logprobs": [],
        }));
        self.emit(
            "response.content_part.done",
            json!({
                "item_id": id, "output_index": index, "content_index": 0, "part": part,
            }),
        );
        self.finish_item(
            index,
            OutputItem::Message {
                id,
                role: "assistant",
                status,
                content: vec![part],
            },
        );
    }

    fn open_reasoning(&mut self) -> usize {
        let index = self.response.output.len();
        let id = self.item_id("rs", index);
        self.add_item(OutputItem::Reasoning {
            id: id.clone(),
            summary: Vec::new(),
            status: ItemStatus::InProgress,
        });
        self.emit(
            "response.reasoning_summary_part.added",
            json!({
                "item_id": id, "output_index": index, "summary_index": 0,
                "part": SummaryPart::SummaryText { text: String::new() },
            }),
        );
        index
    }

    fn close_reasoning(&mut self, item: StreamedItem, status: ItemStatus) {
        let index = item.index;
        let id = self.item_id("rs", index);
        let text = item.chunks.concat();
        self.emit(
            "response.reasoning_summary_text.done",
            json!({
                "item_id": id, "output_index": index, "summary_index": 0, "text": text,
            }),
        );
        let part = SummaryPart::SummaryText { text };
        self.emit(
            "response.reasoning_summary_part.done",
            json!({
                "item_id": id, "output_index": index, "summary_index": 0, "part": part,
            }),
        );
        self.finish_item(
            index,
            OutputItem::Reasoning {
                id,
                summary: vec![part],
                status,
            },
        );
    }

    fn start_sandbox_call(&mut self, call_id: &str, name: &str, input: &Value) -> usize {
        let index = self.response.output.len();
        let id = self.item_id("mcp", index);
        self.add_item(OutputItem::McpCall {
            id: id.clone(),
            server_label: SERVER_LABEL,
            name: name.into(),
            arguments: String::new(),
            status: ItemStatus::InProgress,
            output: None,
            error: None,
            approval_request_id: None,
            exit_code: None,
            duration_ms: None,
        });
        self.emit(
            "response.mcp_call.in_progress",
            json!({"item_id": id, "output_index": index}),
        );
        let arguments = input.to_string();
        self.tool_arguments(index, &id, &arguments, true);
        if let OutputItem::McpCall {
            arguments: slot, ..
        } = &mut self.response.output[index]
        {
            *slot = arguments;
        }
        self.round.sandbox.push((call_id.into(), index));
        self.round.seen += 1;
        index
    }

    fn caller_call(&mut self, call_id: &str, name: &str, input: &Value) {
        let index = self.response.output.len();
        let id = self.item_id("fc", index);
        let mut item = OutputItem::FunctionCall {
            id: id.clone(),
            call_id: call_id.into(),
            name: name.into(),
            arguments: String::new(),
            status: ItemStatus::InProgress,
        };
        self.add_item(item.clone());
        let arguments = input.to_string();
        self.tool_arguments(index, &id, &arguments, false);
        if let OutputItem::FunctionCall {
            arguments: slot,
            status,
            ..
        } = &mut item
        {
            *slot = arguments;
            *status = ItemStatus::Completed;
        }
        self.finish_item(index, item);
    }

    fn tool_finished(&mut self, outcome: &ToolOutcome, dispatched: bool) {
        // Only a cancel stops the engine's caller waits. After a fatal sandbox result
        // it still waits for the caller's answers, so they must be announced.
        self.round.ending |= outcome.cancelled();
        let waiting = self
            .round
            .waiting
            .iter()
            .position(|call| call.id == outcome.id && call.name == outcome.name);
        if let Some(pos) = waiting {
            if dispatched || outcome.output["error"]["code"] != "duplicate_call_id" {
                self.round.waiting.remove(pos);
            } else {
                // This block was refused before dispatch. The first call still waits.
                self.round.seen += 1;
            }
        } else if self.caller_tools.contains(&outcome.name) {
            self.round.seen += 1;
        } else if let Some(pos) = self
            .round
            .sandbox
            .iter()
            .position(|(id, _)| *id == outcome.id)
        {
            let (_, index) = self.round.sandbox.remove(pos);
            self.finish_sandbox_call(index, outcome);
        } else if !dispatched && sandcrab_sdk::TOOL_NAMES.contains(&outcome.name.as_str()) {
            // A built-in tool can fail before dispatch, for example on sandbox startup.
            let index = self.start_sandbox_call(&outcome.id, &outcome.name, &outcome.input);
            self.round.sandbox.pop();
            self.finish_sandbox_call(index, outcome);
        } else if !dispatched {
            // An unannounced non-sandbox call was refused before dispatch.
            self.round.seen += 1;
        }
        // An unmatched dispatched result belongs to the previous response's caller.
    }

    fn finish_sandbox_call(&mut self, index: usize, outcome: &ToolOutcome) {
        let id = self.item_id("mcp", index);
        let output = &outcome.output;
        let (status, text, error, event) = if outcome.is_error {
            let message = output["error"]["message"]
                .as_str()
                .map_or_else(|| output.to_string(), str::to_owned);
            (
                ItemStatus::Failed,
                None,
                Some(message),
                "response.mcp_call.failed",
            )
        } else {
            (
                ItemStatus::Completed,
                Some(tool_output(&outcome.name, output)),
                None,
                "response.mcp_call.completed",
            )
        };
        self.emit(event, json!({"item_id": id, "output_index": index}));
        self.finish_item(
            index,
            OutputItem::McpCall {
                id,
                server_label: SERVER_LABEL,
                name: outcome.name.clone(),
                arguments: outcome.input.to_string(),
                status,
                output: text,
                error,
                approval_request_id: None,
                exit_code: output["exit_code"].as_i64(),
                duration_ms: output["duration_ms"]
                    .as_u64()
                    .or_else(|| u64::try_from(outcome.elapsed.as_millis()).ok()),
            },
        );
    }

    fn tool_arguments(&mut self, index: usize, id: &str, arguments: &str, mcp: bool) {
        let (delta, done) = if mcp {
            (
                "response.mcp_call_arguments.delta",
                "response.mcp_call_arguments.done",
            )
        } else {
            (
                "response.function_call_arguments.delta",
                "response.function_call_arguments.done",
            )
        };
        self.emit(
            delta,
            json!({"item_id": id, "output_index": index, "delta": arguments}),
        );
        self.emit(
            done,
            json!({"item_id": id, "output_index": index, "arguments": arguments}),
        );
    }

    fn maybe_pause(&mut self) {
        if self.round.expected == self.round.seen
            && !self.round.waiting.is_empty()
            && self.round.sandbox.is_empty()
            && self.sandbox_failure.is_none()
            && !self.round.ending
        {
            for call in std::mem::take(&mut self.round.waiting) {
                self.caller_call(&call.id, &call.name, &call.input);
                self.waiting_call_ids.push(call.id);
            }
            self.finish(ResponseStatus::Completed, "response.completed");
        }
    }

    fn finish_turn(&mut self, outcome: &TurnOutcome) {
        if matches!(
            outcome,
            TurnOutcome::Done | TurnOutcome::MaxTurns | TurnOutcome::Refused
        ) {
            self.commit_model_output();
        } else {
            // A cancel or a failure keeps none of the uncommitted attempt.
            self.settle_model_output(ItemStatus::Incomplete);
        }
        self.round.waiting.clear();
        if let Some(message) = self.sandbox_failure.take() {
            self.fail("server_error", message);
            return;
        }
        match outcome {
            TurnOutcome::Done => self.finish(ResponseStatus::Completed, "response.completed"),
            // The SDKs have no response.cancelled event. The envelope keeps the
            // cancelled status, while incomplete is the SDK-known terminal event.
            TurnOutcome::Interrupted => {
                self.finish(ResponseStatus::Cancelled, "response.incomplete")
            }
            TurnOutcome::MaxTurns | TurnOutcome::Refused => {
                let reason = if matches!(outcome, TurnOutcome::MaxTurns) {
                    "max_turns"
                } else {
                    "content_filter"
                };
                self.response.incomplete_details = Some(IncompleteDetails { reason });
                self.finish(ResponseStatus::Incomplete, "response.incomplete");
            }
            TurnOutcome::Failed(message) => self.fail("server_error", message.clone()),
            TurnOutcome::SandboxLost(message) => self.fail("sandbox_lost", message.clone()),
            TurnOutcome::ContextFull(message) => {
                self.fail("context_length_exceeded", message.clone())
            }
            TurnOutcome::BudgetExceeded(message) => self.fail("budget_exceeded", message.clone()),
            TurnOutcome::LoopDetected(message) => self.fail("loop_detected", message.clone()),
        }
    }

    fn fail(&mut self, code: &'static str, message: String) {
        self.response.error = Some(ResponseError { code, message });
        self.finish(ResponseStatus::Failed, "response.failed");
    }

    fn finish(&mut self, status: ResponseStatus, event: &'static str) {
        self.response.status = status;
        self.response.usage = Some(self.usage.into());
        self.terminal = true;
        self.lifecycle(event);
    }

    fn item_id(&self, prefix: &str, index: usize) -> String {
        format!("{prefix}_{}_{index}", self.response.id)
    }

    fn add_item(&mut self, item: OutputItem) {
        let index = self.response.output.len();
        self.emit(
            "response.output_item.added",
            json!({"output_index": index, "item": item}),
        );
        self.response.output.push(item);
    }

    fn finish_item(&mut self, index: usize, item: OutputItem) {
        self.emit(
            "response.output_item.done",
            json!({"output_index": index, "item": item}),
        );
        self.response.output[index] = item;
    }

    fn lifecycle(&mut self, event: &'static str) {
        self.emit(event, json!({"response": self.response}));
    }

    fn emit(&mut self, kind: &'static str, payload: Value) {
        self.events
            .push(SseEvent::new(kind, self.next_sequence, payload));
        self.next_sequence += 1;
    }
}

fn tool_output(name: &str, output: &Value) -> String {
    if name == "bash"
        && let Some(stdout) = output["stdout"].as_str()
    {
        let stderr = output["stderr"].as_str().unwrap_or_default();
        let separator = if stdout.is_empty() || stderr.is_empty() || stdout.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        format!("{stdout}{separator}{stderr}")
    } else {
        output
            .as_str()
            .map_or_else(|| output.to_string(), str::to_owned)
    }
}

impl From<Usage> for ResponseUsage {
    fn from(usage: Usage) -> Self {
        let input_tokens = usage
            .input_tokens
            .saturating_add(usage.cache_creation_input_tokens)
            .saturating_add(usage.cache_read_input_tokens);
        Self {
            input_tokens,
            output_tokens: usage.output_tokens,
            total_tokens: input_tokens.saturating_add(usage.output_tokens),
            input_tokens_details: InputTokensDetails {
                cached_tokens: usage.cache_read_input_tokens,
            },
            output_tokens_details: OutputTokensDetails {
                reasoning_tokens: 0,
            },
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn translates_echoes_as_history_and_extracts_trailing_answers() {
        let body = json!({"input":[
            {"role":"user","content":"weather"},
            {"type":"mcp_call","id":"mcp_a","name":"bash","arguments":"{}","server_label":"sandcrab","output":"ok"},
            {"type":"function_call","name":"weather","arguments":"{}","call_id":"call_a"},
            {"type":"function_call_output","call_id":"call_a","output":"sunny"}
        ]});
        let request = CreateResponseRequest::parse(body.to_string().as_bytes()).unwrap();
        let input = translate_input(request.input.as_ref().unwrap()).unwrap();
        assert_eq!(input.action, InputAction::Continue);
        assert_eq!(input.answers, vec![("call_a".into(), json!("sunny"))]);
        assert_eq!(input.history[1]["content"][0]["id"], "mcp_a");
        assert_eq!(input.history[2]["content"][0]["tool_use_id"], "mcp_a");
    }

    #[test]
    fn mixed_rounds_complete_only_after_all_calls_are_accounted_for() {
        let request = CreateResponseRequest::parse(
            br#"{"tools":[
            {"type":"function","name":"first"},{"type":"function","name":"second"}
        ]}"#,
        )
        .unwrap();
        let events = [
            tool_block(),
            EventKind::Retry {
                attempt: 1,
                wait: Default::default(),
                reason: "retry".into(),
            },
            tool_block(),
            tool_block(),
            tool_block(),
            EventKind::ToolCallStarted {
                id: "bash1".into(),
                name: "bash".into(),
                input: json!({"command":"echo ok"}),
            },
            EventKind::ToolCallWaiting {
                id: "call1".into(),
                name: "first".into(),
                input: json!({}),
            },
            bash_finished(),
            EventKind::ToolCallWaiting {
                id: "call2".into(),
                name: "second".into(),
                input: json!({}),
            },
        ];
        let replay = || {
            let mut translation = ResponseTranslator::new("resp_1", "model", 23, &request);
            let mut stream = translation.take_events();
            for (i, kind) in events.iter().enumerate() {
                translation.push(&engine_event(i, kind.clone()));
                stream.extend(translation.take_events());
                assert_eq!(
                    stream.last().unwrap().event_type() == "response.completed",
                    i == events.len() - 1
                );
            }
            assert_eq!(translation.waiting_call_ids(), ["call1", "call2"]);
            let output = json!(translation.response())["output"].clone();
            assert_eq!(
                output[0],
                json!({
                    "id":"mcp_resp_1_0","type":"mcp_call","server_label":"sandcrab","status":"completed",
                    "name":"bash","arguments":"{\"command\":\"echo ok\"}","output":"ok\nwarning",
                    "error":null,"approval_request_id":null,"exit_code":0,"duration_ms":12
                })
            );
            assert_eq!(output[1]["type"], "function_call");
            assert_eq!(output[2]["call_id"], "call2");
            assert!(stream.iter().enumerate().all(|(i, event)| {
                event.sequence_number == i as u64 && event.event_type().starts_with("response.")
            }));
            serde_json::to_vec(&stream).unwrap()
        };
        assert_eq!(replay(), replay());
    }

    fn engine_event(i: usize, kind: EventKind) -> Event {
        Event {
            session: "test".into(),
            seq: i as u64,
            at: Default::default(),
            kind,
        }
    }

    fn tool_block() -> EventKind {
        EventKind::BlockFinished {
            kind: "tool_use".into(),
        }
    }

    fn bash_finished() -> EventKind {
        EventKind::ToolCallFinished {
            outcome: std::sync::Arc::new(ToolOutcome::from_dispatch(
                "bash1",
                "bash",
                json!({"command":"echo ok"}),
                Ok(json!({"stdout":"ok","stderr":"warning","exit_code":0,"duration_ms":12})),
                std::time::Duration::from_millis(15),
            )),
            timing: None,
        }
    }

    fn turn_finished(outcome: TurnOutcome) -> EventKind {
        EventKind::TurnFinished {
            turn: 1,
            outcome,
            usage: Usage::default(),
            timings: Default::default(),
            in_flight: None,
            failure: None,
        }
    }

    #[test]
    fn deltas_stream_live_and_a_retry_closes_the_voided_item_as_incomplete() {
        let request = CreateResponseRequest {
            background: true,
            ..Default::default()
        };
        let mut translation = ResponseTranslator::new("resp_1", "model", 1, &request);
        let events = [
            EventKind::TurnStarted { turn: 1 },
            EventKind::TextDelta {
                text: "discard".into(),
            },
            EventKind::Retry {
                attempt: 1,
                wait: Default::default(),
                reason: "retry".into(),
            },
            EventKind::ThinkingDelta {
                text: "reason".into(),
            },
            EventKind::TextDelta {
                text: "keep".into(),
            },
            turn_finished(TurnOutcome::Done),
        ];
        let mut stream = translation.take_events();
        let mut per_event = Vec::new();
        for (i, kind) in events.into_iter().enumerate() {
            translation.push(&engine_event(i, kind));
            let batch = translation.take_events();
            per_event.push(batch.iter().map(SseEvent::event_type).collect::<Vec<_>>());
            stream.extend(batch);
        }
        // Each delta is sent by the push that carries it, not at the step's end.
        assert_eq!(
            per_event[1],
            [
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
            ]
        );
        assert_eq!(
            per_event[2],
            [
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
            ]
        );
        assert_eq!(
            per_event[3],
            [
                "response.output_item.added",
                "response.reasoning_summary_part.added",
                "response.reasoning_summary_text.delta",
            ]
        );
        assert_eq!(
            per_event[4],
            [
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
            ]
        );
        let types: Vec<_> = stream.iter().map(SseEvent::event_type).collect();
        assert_eq!(
            types,
            [
                "response.created",
                "response.queued",
                "response.in_progress",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.output_item.added",
                "response.reasoning_summary_part.added",
                "response.reasoning_summary_text.delta",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.reasoning_summary_text.done",
                "response.reasoning_summary_part.done",
                "response.output_item.done",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.completed",
            ],
        );
        assert!(
            stream
                .iter()
                .enumerate()
                .all(|(i, event)| { event.sequence_number == i as u64 })
        );
        assert_eq!(stream[0].payload["response"]["status"], "queued");
        assert_eq!(stream[5].payload["delta"], "discard");
        assert_eq!(stream[8].payload["item"]["id"], "msg_resp_1_0");
        assert_eq!(stream[8].payload["item"]["status"], "incomplete");
        assert_eq!(stream[11].payload["summary_index"], 0);
        assert_eq!(stream[11].payload["item_id"], "rs_resp_1_1");
        assert_eq!(stream[14].payload["content_index"], 0);
        assert_eq!(stream[14].payload["item_id"], "msg_resp_1_2");
        assert_eq!(stream[17].payload["item"]["status"], "completed");
        assert_eq!(stream[20].payload["item"]["status"], "completed");
        let output = json!(translation.response())["output"].clone();
        assert_eq!(output[0]["status"], "incomplete");
        assert_eq!(output[0]["content"][0]["text"], "discard");
        assert_eq!(output[1]["type"], "reasoning");
        assert_eq!(output[1]["status"], "completed");
        assert_eq!(output[1]["summary"][0]["text"], "reason");
        assert_eq!(output[2]["status"], "completed");
        assert_eq!(output[2]["content"][0]["text"], "keep");
    }

    #[test]
    fn a_failed_turn_closes_the_streamed_item_as_incomplete() {
        let request = CreateResponseRequest::default();
        let mut translation = ResponseTranslator::new("resp_1", "model", 1, &request);
        for (i, kind) in [
            EventKind::ThinkingDelta {
                text: "half".into(),
            },
            turn_finished(TurnOutcome::Failed("model down".into())),
        ]
        .into_iter()
        .enumerate()
        {
            translation.push(&engine_event(i, kind));
        }
        let stream = translation.take_events();
        let types: Vec<_> = stream.iter().map(SseEvent::event_type).collect();
        assert_eq!(
            types[types.len() - 2..],
            ["response.output_item.done", "response.failed"]
        );
        let response = json!(translation.response());
        assert_eq!(response["status"], "failed");
        assert_eq!(response["output"][0]["type"], "reasoning");
        assert_eq!(response["output"][0]["status"], "incomplete");
        assert_eq!(response["output"][0]["summary"][0]["text"], "half");
    }

    #[test]
    fn echoed_incomplete_assistant_messages_stay_out_of_the_history() {
        let request = CreateResponseRequest::parse(
            br#"{"input":[
            {"role":"user","content":"hi"},
            {"type":"message","role":"assistant","status":"incomplete",
             "content":[{"type":"output_text","text":"discard"}]},
            {"type":"message","role":"assistant","status":"completed",
             "content":[{"type":"output_text","text":"keep"}]},
            {"role":"user","content":"again"}
        ]}"#,
        )
        .unwrap();
        let input = translate_input(request.input.as_ref().unwrap()).unwrap();
        assert_eq!(input.action, InputAction::Prompt("again".into()));
        assert_eq!(
            input.history,
            vec![
                json!({"role":"user","content":[{"type":"text","text":"hi"}]}),
                json!({"role":"assistant","content":[{"type":"text","text":"keep"}]}),
            ]
        );
    }

    #[test]
    fn a_new_step_resets_the_tool_count_and_pure_caller_rounds_wait_for_all_calls() {
        let request = CreateResponseRequest::default();
        let mut translation = ResponseTranslator::new("resp_1", "model", 1, &request);
        let events = [
            tool_block(),
            bash_finished(),
            tool_block(),
            tool_block(),
            EventKind::ToolCallWaiting {
                id: "a".into(),
                name: "first".into(),
                input: json!({}),
            },
            EventKind::ToolCallWaiting {
                id: "b".into(),
                name: "second".into(),
                input: json!({}),
            },
        ];
        for (i, kind) in events.into_iter().enumerate() {
            translation.push(&engine_event(i, kind));
            assert_eq!(translation.is_terminal(), i == 5);
        }
        assert_eq!(translation.waiting_call_ids(), ["a", "b"]);
    }

    #[test]
    fn lazy_sandbox_failure_and_cancellation_close_only_the_response() {
        let request = CreateResponseRequest::default();
        let mut failed = ResponseTranslator::new("resp_failed", "model", 1, &request);
        for (i, kind) in [
            tool_block(),
            EventKind::SandboxFailed {
                message: "could not start".into(),
            },
            EventKind::ToolCallFinished {
                outcome: std::sync::Arc::new(ToolOutcome::harness_error(
                    "bash1",
                    "bash",
                    json!({}),
                    "sandbox_lost",
                    "could not start",
                )),
                timing: None,
            },
            turn_finished(TurnOutcome::SandboxLost("could not start".into())),
        ]
        .into_iter()
        .enumerate()
        {
            failed.push(&engine_event(i, kind));
        }
        let response = json!(failed.response());
        assert_eq!(response["status"], "failed");
        assert_eq!(
            response["error"],
            json!({"code":"server_error","message":"could not start"})
        );
        assert_eq!(response["output"][0]["status"], "failed");
        assert_eq!(response["output"][0]["error"], "could not start");
        assert!(response["output"][0]["output"].is_null());
        let stream = failed.take_events();
        assert!(
            stream
                .iter()
                .any(|event| event.event_type() == "response.mcp_call.failed")
        );
        assert_eq!(stream.last().unwrap().event_type(), "response.failed");

        let mut cancelled = ResponseTranslator::new("resp_cancelled", "model", 2, &request);
        cancelled.push(&engine_event(0, bash_finished()));
        cancelled.push(&engine_event(1, turn_finished(TurnOutcome::Interrupted)));
        let response = json!(cancelled.response());
        assert_eq!(response["status"], "cancelled");
        assert_eq!(response["output"][0]["status"], "completed");
        assert_eq!(
            cancelled.take_events().last().unwrap().event_type(),
            "response.incomplete"
        );
    }

    #[test]
    fn assistant_images_are_refused_even_without_wire_validation() {
        let input: ResponseInput = serde_json::from_value(json!([
            {"role":"user","content":"look"},
            {"role":"assistant","content":[
                {"type":"output_text","text":"here"},
                {"type":"input_image","image_url":"data:image/png;base64,b2s="}
            ]},
            {"role":"user","content":"again"}
        ]))
        .unwrap();
        let error = translate_input(&input).unwrap_err();
        assert_eq!(error.status, 400);
        assert_eq!(error.body.error.param.as_deref(), Some("input"));
    }

    #[test]
    fn a_lost_sandbox_in_a_mixed_round_still_announces_the_caller_calls() {
        let request =
            CreateResponseRequest::parse(br#"{"tools":[{"type":"function","name":"first"}]}"#)
                .unwrap();
        let mut lost = ToolOutcome::harness_error(
            "bash1",
            "bash",
            json!({"command":"echo ok"}),
            "sandbox_unavailable",
            "sandbox gone",
        );
        lost.fatal = true;
        let events = [
            tool_block(),
            tool_block(),
            EventKind::ToolCallStarted {
                id: "bash1".into(),
                name: "bash".into(),
                input: json!({"command":"echo ok"}),
            },
            EventKind::ToolCallWaiting {
                id: "call1".into(),
                name: "first".into(),
                input: json!({}),
            },
            EventKind::ToolCallFinished {
                outcome: std::sync::Arc::new(lost),
                timing: None,
            },
        ];
        let mut translation = ResponseTranslator::new("resp_1", "model", 1, &request);
        for (i, kind) in events.into_iter().enumerate() {
            translation.push(&engine_event(i, kind));
        }
        assert!(translation.is_terminal());
        assert_eq!(translation.waiting_call_ids(), ["call1"]);
        let response = json!(translation.response());
        assert_eq!(response["status"], "completed");
        assert_eq!(response["output"][0]["type"], "mcp_call");
        assert_eq!(response["output"][0]["status"], "failed");
        assert_eq!(response["output"][0]["error"], "sandbox gone");
        assert_eq!(response["output"][1]["type"], "function_call");
        assert_eq!(response["output"][1]["call_id"], "call1");
        assert_eq!(
            translation.take_events().last().unwrap().event_type(),
            "response.completed"
        );
    }

    #[test]
    fn resume_only_answers_and_image_prompts_keep_their_content() {
        let request = CreateResponseRequest::parse(
            br#"{"input":[
            {"type":"function_call_output","call_id":"a","output":"first"},
            {"type":"function_call_output","call_id":"b","output":"second"}
        ]}"#,
        )
        .unwrap();
        let input = translate_input(request.input.as_ref().unwrap()).unwrap();
        assert!(input.history.is_empty());
        assert_eq!(input.action, InputAction::AnswerWaiting);
        assert_eq!(
            input.answers,
            vec![("a".into(), json!("first")), ("b".into(), json!("second"))]
        );

        let request = CreateResponseRequest::parse(
            br#"{"input":[
            {"role":"developer","content":"instructions"},
            {"type":"message","role":"user","content":[
                {"type":"input_text","text":"look"},
                {"type":"input_image","image_url":"data:image/png;base64,b2s="}
            ]}
        ]}"#,
        )
        .unwrap();
        let input = translate_input(request.input.as_ref().unwrap()).unwrap();
        assert_eq!(input.action, InputAction::Continue);
        assert_eq!(input.instructions, ["instructions"]);
        assert_eq!(
            input.history[0]["content"][1]["source"],
            json!({"type":"base64","media_type":"image/png","data":"b2s="})
        );
    }
}
