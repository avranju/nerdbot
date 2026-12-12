//! Agent loop — the harness-controlled iterative execution engine.
//!
//! The loop continues until:
//! - The model returns final text (no tool calls)
//! - Max tool iterations are reached
//! - An unrecoverable error occurs

use genai::chat::{ChatMessage, ChatRequest, MessageContent, ToolResponse};
use tracing::{debug, error, info, instrument};

use crate::agent::outcome::{AgentOutcome, AgentResult, RunMetadata, RunTokenUsage};
use crate::agent::run_mode::AgentRunMode;
use crate::error::AgentError;
use crate::llm::LlmExecutor;
use crate::tools::registry::ToolRegistry;
use crate::tools::traits::ToolContext;

#[derive(serde::Serialize)]
struct ToolPayload<'a> {
    tool_name: &'a str,
    success: bool,
    summary: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<&'a serde_json::Value>,
    sent: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

// Serialize directly into bounded storage without cloning the tool's JSON.
fn bounded_payload(payload: &ToolPayload<'_>, limit: usize) -> String {
    let mut buf = vec![0; limit];
    let mut cursor = std::io::Cursor::new(buf.as_mut_slice());
    if serde_json::to_writer(&mut cursor, payload).is_err() {
        return r#"{"omitted":"tool result exceeded budget"}"#.into();
    }
    let len = cursor.position() as usize;
    buf.truncate(len);
    String::from_utf8(buf).expect("JSON is UTF-8")
}

/// Configuration for the agent loop.
#[derive(Debug, Clone)]
pub struct AgentLoopConfig {
    /// Maximum number of tool-loop iterations.
    pub max_tool_iterations: u32,
    /// LLM model name to use for requests.
    pub llm_model: String,
    /// LLM temperature to use for requests.
    pub llm_temperature: f32,
    /// LLM max output tokens to use for requests.
    pub llm_max_output_tokens: u32,
    pub budget: crate::context::budget::ContextBudget,
}

impl Default for AgentLoopConfig {
    fn default() -> Self {
        Self {
            max_tool_iterations: 10,
            llm_model: String::new(),
            llm_temperature: 0.0,
            llm_max_output_tokens: 0,
            budget: Default::default(),
        }
    }
}

/// Run the agent loop for a single turn.
///
/// The messages parameter should already be assembled by [`crate::context::manager::ContextManager`]
/// with bounded context (summary + recent messages). This function appends
/// personality as a system message and tool specs.
///
/// 1. Loop: send request to provider, execute tool calls, repeat.
/// 2. Return final text or an error.
#[instrument(skip(ctx, executor, registry, config), fields(run_mode = ?ctx.run_mode))]
pub async fn run_agent(
    ctx: &AgentContext,
    executor: &dyn LlmExecutor,
    registry: &ToolRegistry,
    config: &AgentLoopConfig,
) -> Result<AgentResult, AgentError> {
    // Background MCP discovery must not change specs or dispatch during this run.
    let registry = registry.snapshot();
    let mut working_messages = crate::context::history::normalize_history(&ctx.messages);

    // Only the operator personality has system authority.
    if !ctx.personality.is_empty() {
        working_messages.insert(
            0,
            ChatMessage::system(MessageContent::from_text(&ctx.personality)),
        );
    }

    let specs = registry.specs();
    let spec_tokens = if specs.is_empty() {
        0
    } else {
        serde_json::to_vec(&specs)
            .map_err(|_| AgentError::Context("invalid tool specs".into()))?
            .len()
            .div_ceil(4)
    };
    let cost = |messages: &[ChatMessage]| {
        spec_tokens
            + messages
                .iter()
                .map(crate::context::manager::estimate_tokens_for_message)
                .sum::<usize>()
    };
    let limit = config
        .budget
        .context_window_tokens
        .saturating_sub(config.budget.reserved_output_tokens);
    let mut remaining_results = config.budget.reserved_tool_loop_tokens.saturating_mul(4);
    let too_large = || AgentError::Context("tool exchange exceeds model input budget".into());
    let mut total_input_tokens: usize = 0;
    let mut total_output_tokens: usize = 0;
    let mut sent_user_message = false;

    debug!(
        iterations_limit = config.max_tool_iterations,
        tools_count = registry.len(),
        message_count = working_messages.len(),
        "starting agent loop"
    );

    for step in 0..config.max_tool_iterations {
        let iterations = step + 1;

        // Build the ChatRequest for this iteration
        if cost(&working_messages) > limit {
            return Err(too_large());
        }
        let mut request = ChatRequest::new(working_messages.clone());

        if !registry.is_empty() {
            request = request.with_tools(specs.clone());
        }

        // Build chat options
        let chat_options = genai::chat::ChatOptions::default()
            .with_temperature(config.llm_temperature as f64)
            .with_max_tokens(config.llm_max_output_tokens);

        // Call the LLM
        let response = executor
            .complete(&config.llm_model, request, chat_options)
            .await?;

        // Track token usage from genai response
        if let Some(input) = response.usage.prompt_tokens {
            total_input_tokens += input.max(0) as usize;
        }
        if let Some(output) = response.usage.completion_tokens {
            total_output_tokens += output.max(0) as usize;
        }

        let tool_calls: Vec<genai::chat::ToolCall> =
            response.tool_calls().into_iter().cloned().collect();
        let final_text = response.content.joined_texts();

        debug!(
            step = step + 1,
            has_tool_calls = !tool_calls.is_empty(),
            assistant_text_present = final_text
                .as_deref()
                .map(|s| !s.is_empty())
                .unwrap_or(false),
            "LLM response"
        );

        // Check if the model returned final text (no tool calls)
        if tool_calls.is_empty() {
            match &final_text {
                Some(text) if !text.is_empty() => {
                    info!(
                        iterations = iterations,
                        final_text_length = text.len(),
                        "agent completed with final text"
                    );

                    return Ok(AgentResult {
                        outcome: AgentOutcome::FinalText(text.clone()),
                        metadata: RunMetadata {
                            iterations,
                            token_usage: RunTokenUsage {
                                input_tokens: total_input_tokens,
                                output_tokens: total_output_tokens,
                                total_tokens: total_input_tokens + total_output_tokens,
                            },
                            sent_user_message,
                        },
                    });
                }
                _ => {
                    // No tool calls and no text (or empty text) — silent completion
                    info!(
                        iterations = iterations,
                        "agent completed silently (no tool calls, no final text)"
                    );

                    return Ok(AgentResult {
                        outcome: AgentOutcome::Silent,
                        metadata: RunMetadata {
                            iterations,
                            token_usage: RunTokenUsage {
                                input_tokens: total_input_tokens,
                                output_tokens: total_output_tokens,
                                total_tokens: total_input_tokens + total_output_tokens,
                            },
                            sent_user_message,
                        },
                    });
                }
            }
        }

        // Check access before executing tool calls
        let address = ctx.run_mode.address();
        let sender = ctx.run_mode.sender();
        if let (Some(address), Some(sender)) = (address, sender)
            && !ctx.access_policy.is_allowed(address, sender)
        {
            return Err(AgentError::PermissionDenied);
        }

        // Execute tool calls and collect results
        let tool_ctx = ToolContext {
            run_mode: ctx.run_mode.clone(),
            workspace_root: ctx.workspace_root.clone(),
            access_policy: ctx.access_policy.clone(),
            channel_registry: ctx.channel_registry.clone(),
            pool: ctx.pool.clone(),
            scheduler_notifier: ctx.scheduler_notifier.clone(),
        };

        // Preflight the whole batch, including space for a matching omission
        // marker for every result, before performing any external effects.
        let assistant_message = ChatMessage::assistant(response.content)
            .with_reasoning_content(response.reasoning_content);
        let overhead = tool_calls
            .iter()
            .map(|c| c.call_id.len() + c.fn_name.len() + 64)
            .sum::<usize>();
        let available = limit
            .saturating_sub(
                cost(&working_messages)
                    + crate::context::manager::estimate_tokens_for_message(&assistant_message),
            )
            .saturating_mul(4);
        let mut batch = available
            .min(remaining_results)
            .min(32768)
            .checked_sub(overhead)
            .ok_or_else(too_large)?;
        remaining_results -= overhead;
        let mut tool_responses = Vec::new();
        for tool_call in &tool_calls {
            let output = registry.execute(tool_call, tool_ctx.clone()).await;
            let error;
            let payload = match &output {
                Ok(output) => {
                    if tool_call.fn_name == "send_user_message"
                        && output.data.get("sent").and_then(|v| v.as_bool()) == Some(true)
                    {
                        sent_user_message = true;
                    }

                    ToolPayload {
                        tool_name: &tool_call.fn_name,
                        success: output.success,
                        summary: &output.summary,
                        data: Some(&output.data),
                        sent: output.data.get("sent").and_then(|v| v.as_bool()),
                        error: None,
                    }
                }
                Err(e) => {
                    error = e.to_string();
                    ToolPayload {
                        tool_name: &tool_call.fn_name,
                        success: false,
                        summary: &error,
                        data: None,
                        sent: None,
                        error: Some(&error),
                    }
                }
            };
            let content = bounded_payload(&payload, batch.min(16384));
            let used = content.len().saturating_sub(64);
            batch -= used;
            remaining_results -= used;
            tool_responses.push(ToolResponse::from_tool_call(tool_call, content));
        }
        let tool_calls_count = tool_calls.len();
        let results_count = tool_responses.len();
        let tool_message = ChatMessage::from(tool_responses);

        working_messages.push(assistant_message);
        working_messages.push(tool_message);
        // Apply the same validation to unexpected malformed batches or reused
        // provider IDs before persistence and before the next LLM request.
        working_messages = crate::context::history::normalize_history(&working_messages);
        if cost(&working_messages) > limit {
            return Err(too_large());
        }
        if !ctx.session_id.is_empty()
            && let Some(ref pool) = ctx.pool
        {
            let end = working_messages.len();
            crate::storage::messages::create_tool_exchange(
                pool,
                &ctx.session_id,
                &working_messages[end - 2],
                &working_messages[end - 1],
            )
            .await?;
        }

        debug!(
            step = step + 1,
            tool_calls_count,
            results_count,
            message_count = working_messages.len(),
            "tool calls executed, continuing loop"
        );
    }

    // Max iterations exceeded
    error!(
        max_iterations = config.max_tool_iterations,
        "agent loop exceeded max tool iterations"
    );

    Err(AgentError::MaxToolIterationsExceeded(
        config.max_tool_iterations,
    ))
}

/// Context passed to the agent loop.
///
/// Contains everything the loop needs to build requests and execute tools.
pub struct AgentContext {
    /// The run mode (interactive, scheduled, internal).
    pub run_mode: AgentRunMode,
    /// Personality/system prompt content.
    pub personality: String,
    /// Current conversation messages (for context assembly).
    pub messages: Vec<ChatMessage>,
    /// Workspace root path.
    pub workspace_root: std::path::PathBuf,
    /// Channel-qualified access policy for this run.
    pub access_policy: crate::channel::ChannelAccessPolicy,
    /// Registered outbound communication channels.
    pub channel_registry: Option<std::sync::Arc<crate::channel::ChannelRegistry>>,
    /// Database pool for tools needing access to storage
    pub pool: Option<sqlx::SqlitePool>,
    /// Chat session ID for atomically persisting assistant-call/result exchanges.
    /// Callers own the user prompt and final reply writes.
    pub session_id: String,
    /// Notifier to wake up the scheduler service loop instantly
    pub scheduler_notifier: Option<std::sync::Arc<tokio::sync::Notify>>,
}

impl AgentContext {
    /// Construct a minimal `AgentContext` for testing.
    pub fn new(
        channel_id: &str,
        run_mode: AgentRunMode,
        personality: String,
        workspace_root: std::path::PathBuf,
        allowed_chat_ids: Vec<i64>,
        allowed_user_ids: Vec<i64>,
    ) -> Self {
        let allowed_conversations = allowed_chat_ids
            .into_iter()
            .map(|id| crate::channel::ConversationAddressPattern {
                channel_id: channel_id.to_string(),
                conversation_id: id.to_string(),
                thread_id: None,
            })
            .collect();
        Self {
            run_mode,
            personality,
            messages: Vec::new(),
            workspace_root,
            access_policy: crate::channel::ChannelAccessPolicy {
                allowed_conversations,
                allowed_senders: allowed_user_ids
                    .into_iter()
                    .map(|id| id.to_string())
                    .collect(),
            },
            channel_registry: None,
            pool: None,
            session_id: String::new(),
            scheduler_notifier: None,
        }
    }
}
