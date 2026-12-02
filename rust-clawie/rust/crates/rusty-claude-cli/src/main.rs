#![allow(
    dead_code,
    unused_imports,
    unused_variables,
    clippy::unneeded_struct_pattern,
    clippy::unnecessary_wraps,
    clippy::unused_self
)]
mod init;
mod input;
mod mascot;
mod render;
mod setup_wizard;
mod team;
mod tui;
mod webui;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::net::TcpListener;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use api::{
    builtin_model_definitions, default_model_for_provider, metadata_for_model,
    parse_provider_preference, provider_preference_from_env, resolve_startup_auth_source,
    AnthropicClient, AuthSource, ContentBlockDelta, InputContentBlock, InputMessage,
    MessageRequest, MessageResponse, OutputContentBlock, PromptCache, ProviderApi, ProviderClient,
    ProviderConnectionOptions, ProviderKind, ProviderSelection, StreamEvent as ApiStreamEvent,
    ToolChoice, ToolDefinition, ToolResultContentBlock, PROVIDER_PREFERENCE_ENV,
};

use commands::{
    handle_agents_slash_command, handle_mcp_slash_command, handle_plugins_slash_command,
    handle_skills_slash_command, render_slash_command_help, render_slash_command_help_filtered,
    resume_supported_slash_commands, slash_command_specs, validate_slash_command_input,
    SlashCommand,
};
use compat_harness::{extract_manifest, UpstreamPaths};
use crossterm::style::Stylize;
use init::initialize_repo;
use plugins::{PluginHooks, PluginManager, PluginManagerConfig, PluginRegistry};
use render::{
    active_terminal_theme, animate_phantom_square_separator, clear_current_line,
    format_tool_timeline_line, format_turn_footer, format_turn_separator_line,
    format_user_turn_header, hold_spinner, lock_stdout, phantom_square_bar,
    phantom_square_separator, prepare_cooked_stdout, release_spinner, set_active_terminal_theme,
    spinner_is_held, write_term_blank, write_term_line, Spinner, TerminalRenderer, TerminalTheme,
};
use runtime::{
    active_lean_mode, agentic_enabled, build_repo_map, clear_oauth_credentials, clear_plan,
    format_agentic_report, format_lean_mode_report, format_plan_report, format_usd,
    generate_pkce_pair, generate_state, git_commit, git_undo_last_commit, lean_command_prompt,
    lean_gain_report, lean_help_report, load_plan, load_system_prompt, parse_model_ref,
    parse_oauth_callback_request_target, persist_agentic, persist_lean_mode, pricing_for_model,
    read_file, resolve_sandbox_status, save_oauth_credentials, save_plan, ApiClient, ApiRequest,
    AssistantEvent, CompactionConfig, ConfigLoader, ConfigSource, ContentBlock, ConversationMessage,
    ConversationRuntime, GitCommitInput, GitUndoInput, LeanMode, McpServerManager, McpTool,
    MessageRole, ModelConnectionDefinition, ModelPricing, OAuthAuthorizationRequest, OAuthConfig,
    OAuthTokenExchangeRequest, PermissionMode, PermissionPolicy, Plan, ProjectContext,
    PromptCacheEvent, RepoMapOptions, ResolvedPermissionMode, RuntimeError, Session, TokenUsage,
    ToolError, ToolExecutor, UsageTracker,
};
use serde::Deserialize;
use serde_json::json;
use tools::{GlobalToolRegistry, RuntimeToolDefinition, ToolSearchOutput};

const DEFAULT_MODEL: &str = "gpt-4.1";
const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-4-6";
const DEFAULT_XAI_MODEL: &str = "grok-3";
fn max_tokens_for_model(model: &str) -> u32 {
    let lower = model.trim().to_ascii_lowercase();
    if lower.starts_with("gpt-") || lower.starts_with("openai/") {
        32_768
    } else if lower.contains("opus") {
        32_000
    } else if lower.starts_with("grok") {
        64_000
    } else {
        64_000
    }
}
const DEFAULT_DATE: &str = "2026-03-31";
const DEFAULT_OAUTH_CALLBACK_PORT: u16 = 4545;
const VERSION: &str = env!("CARGO_PKG_VERSION");
const BUILD_TARGET: Option<&str> = option_env!("TARGET");
const GIT_SHA: Option<&str> = option_env!("GIT_SHA");
const INTERNAL_PROGRESS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3);
const THINKING_LABEL_INTERVAL: Duration = Duration::from_millis(1_400);
const THINKING_LABELS: &[&str] = &[
    "pondering...",
    "contemplating...",
    "sketching...",
    "building...",
    "debugging...",
    "polishing...",
    "got it!",
];
const PRIMARY_SESSION_EXTENSION: &str = "jsonl";
const LEGACY_SESSION_EXTENSION: &str = "json";
const LATEST_SESSION_REFERENCE: &str = "latest";
const SESSION_REFERENCE_ALIASES: &[&str] = &[LATEST_SESSION_REFERENCE, "last", "recent"];
const CLI_OPTION_SUGGESTIONS: &[&str] = &[
    "--help",
    "-h",
    "--version",
    "-V",
    "--model",
    "--output-format",
    "--permission-mode",
    "--theme",
    "--dangerously-skip-permissions",
    "--allowedTools",
    "--allowed-tools",
    "--resume",
    "--print",
    "-p",
];

/// Commands that have a real interactive REPL execution path. The shared
/// manifest also contains compatibility placeholders; those must not appear in
/// a picker where pressing Enter promises a usable action.
const REPL_AVAILABLE_SLASH_COMMANDS: &[&str] = &[
    "help",
    "status",
    "sandbox",
    "compact",
    "bughunter",
    "commit",
    "undo",
    "pr",
    "issue",
    "ultraplan",
    "teleport",
    "debug-tool-call",
    "providers",
    "model",
    "permissions",
    "experimental",
    "agentic",
    "clear",
    "cost",
    "artifacts",
    "artifact-create",
    "artifact-view",
    "resume",
    "config",
    "mcp",
    "chat",
    "steer",
    "follow-up",
    "btw",
    "memory",
    "init",
    "webui",
    "diff",
    "map",
    "lean",
    "lean-review",
    "lean-audit",
    "lean-debt",
    "lean-gain",
    "lean-help",
    "version",
    "logout",
    "export",
    "session",
    "plugin",
    "agents",
    "team",
    "skills",
    "copy",
    "theme",
    "plan",
    "desktop",
    "exit",
];

type AllowedToolSet = BTreeSet<String>;

fn thinking_label_at(elapsed: Duration) -> &'static str {
    let interval_ms = THINKING_LABEL_INTERVAL.as_millis().max(1);
    let index = (elapsed.as_millis() / interval_ms) as usize % THINKING_LABELS.len();
    THINKING_LABELS[index]
}

fn main() {
    if let Err(error) = run() {
        let message = error.to_string();
        if message.contains("`claw --help`") {
            eprintln!("error: {message}");
        } else {
            eprintln!(
                "error: {message}

Run `claw --help` for usage."
            );
        }
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    if let Ok(path) = saved_terminal_theme_path() {
        if let Some(theme) = read_saved_terminal_theme(&path) { set_active_terminal_theme(theme); }
    }
    sync_provider_preference_for_current_dir();
    let args: Vec<String> = env::args().skip(1).collect();
    match parse_args(&args)? {
        CliAction::DumpManifests => dump_manifests(),
        CliAction::BootstrapPlan => print_bootstrap_plan(),
        CliAction::Agents { args } => LiveCli::print_agents(args.as_deref())?,
        CliAction::Mcp { args } => LiveCli::print_mcp(args.as_deref())?,
        CliAction::Skills { args } => LiveCli::print_skills(args.as_deref())?,
        CliAction::PrintSystemPrompt { cwd, date } => print_system_prompt(cwd, date),
        CliAction::Version => print_version(),
        CliAction::ResumeSession {
            session_path,
            commands,
        } => resume_session(&session_path, &commands),
        CliAction::Status {
            model,
            permission_mode,
        } => print_status_snapshot(&model, permission_mode)?,
        CliAction::Map => println!("{}", render_repo_map_report()?),
        CliAction::Sandbox => print_sandbox_status_snapshot()?,
        CliAction::Providers => print_providers_report(),
        CliAction::Experimental { mode } => print_experimental_report(mode.as_deref())?,
        CliAction::Theme { name } => print_theme_report(name.as_deref())?,
        CliAction::Lean { mode } => print_lean_report(mode.as_deref())?,
        CliAction::LeanGain => println!("{}", lean_gain_report()),
        CliAction::LeanHelp => println!("{}", lean_help_report()),
        CliAction::Prompt {
            prompt,
            model,
            output_format,
            allowed_tools,
            permission_mode,
        } => LiveCli::new(model, true, allowed_tools, permission_mode)?
            .run_turn_with_output(&prompt, output_format)?,
        CliAction::Login => run_login()?,
        CliAction::Logout => run_logout()?,
        CliAction::Init => run_init()?,
        CliAction::Setup => setup_wizard::run_setup_wizard()?,
        CliAction::WebUi => {
            if env::var_os("CLAWIE_WEBUI_DAEMON").is_some() {
                let (url, output_dir) = webui::launch()?;
                webui::announce_daemon(&url, &output_dir)?;
                if env::var_os("CLAWIE_WEBUI_EMBEDDED").is_some() {
                    loop { std::thread::park(); }
                } else {
                    webui::keep_alive_in_menu_bar(&url);
                }
            } else {
                let (url, output_dir) = webui::launch_detached()?;
                println!("Web UI opened\n  URL              {url}\n  Saved files      {}\n  Menu bar         Shrimp · Open Web UI / Stop Web Console", output_dir.display());
            }
        }
        CliAction::Repl {
            model,
            allowed_tools,
            permission_mode,
        } => run_repl(model, allowed_tools, permission_mode)?,
        CliAction::Help => print_help(),
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliAction {
    DumpManifests,
    BootstrapPlan,
    Agents {
        args: Option<String>,
    },
    Mcp {
        args: Option<String>,
    },
    Skills {
        args: Option<String>,
    },
    PrintSystemPrompt {
        cwd: PathBuf,
        date: String,
    },
    Version,
    ResumeSession {
        session_path: PathBuf,
        commands: Vec<String>,
    },
    Status {
        model: String,
        permission_mode: PermissionMode,
    },
    Map,
    Sandbox,
    Providers,
    Experimental {
        mode: Option<String>,
    },
    Theme {
        name: Option<String>,
    },
    Lean {
        mode: Option<String>,
    },
    LeanGain,
    LeanHelp,
    Prompt {
        prompt: String,
        model: String,
        output_format: CliOutputFormat,
        allowed_tools: Option<AllowedToolSet>,
        permission_mode: PermissionMode,
    },
    Login,
    Logout,
    Init,
    Setup,
    WebUi,
    Repl {
        model: String,
        allowed_tools: Option<AllowedToolSet>,
        permission_mode: PermissionMode,
    },
    // prompt-mode formatting is only supported for non-interactive runs
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliOutputFormat {
    Text,
    Json,
}

impl CliOutputFormat {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => Err(format!(
                "unsupported value for --output-format: {other} (expected text or json)"
            )),
        }
    }
}

#[allow(clippy::too_many_lines)]
fn parse_args(args: &[String]) -> Result<CliAction, String> {
    let mut model = default_model_for_current_dir();
    let mut output_format = CliOutputFormat::Text;
    let mut permission_mode_override = None;
    let mut wants_help = false;
    let mut wants_version = false;
    let mut allowed_tool_values = Vec::new();
    let mut rest = Vec::new();
    let mut index = 0;

    while index < args.len() {
        match args[index].as_str() {
            "--help" | "-h" if rest.is_empty() => {
                wants_help = true;
                index += 1;
            }
            "--version" | "-V" => {
                wants_version = true;
                index += 1;
            }
            "--model" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --model".to_string())?;
                model = resolve_model_alias(value).to_string();
                index += 2;
            }
            flag if flag.starts_with("--model=") => {
                model = resolve_model_alias(&flag[8..]).to_string();
                index += 1;
            }
            "--output-format" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --output-format".to_string())?;
                output_format = CliOutputFormat::parse(value)?;
                index += 2;
            }
            "--permission-mode" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --permission-mode".to_string())?;
                permission_mode_override = Some(parse_permission_mode_arg(value)?);
                index += 2;
            }
            "--theme" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --theme".to_string())?;
                set_active_terminal_theme(parse_terminal_theme_arg(value)?);
                index += 2;
            }
            flag if flag.starts_with("--output-format=") => {
                output_format = CliOutputFormat::parse(&flag[16..])?;
                index += 1;
            }
            flag if flag.starts_with("--permission-mode=") => {
                permission_mode_override = Some(parse_permission_mode_arg(&flag[18..])?);
                index += 1;
            }
            flag if flag.starts_with("--theme=") => {
                set_active_terminal_theme(parse_terminal_theme_arg(&flag[8..])?);
                index += 1;
            }
            "--dangerously-skip-permissions" => {
                permission_mode_override = Some(PermissionMode::DangerFullAccess);
                index += 1;
            }
            "-p" => {
                // Claw Code compat: -p "prompt" = one-shot prompt
                let prompt = args[index + 1..].join(" ");
                if prompt.trim().is_empty() {
                    return Err("-p requires a prompt string".to_string());
                }
                return Ok(CliAction::Prompt {
                    prompt,
                    model: resolve_model_alias(&model).to_string(),
                    output_format,
                    allowed_tools: normalize_allowed_tools(&allowed_tool_values)?,
                    permission_mode: permission_mode_override
                        .unwrap_or_else(default_permission_mode),
                });
            }
            "--print" => {
                // Claw Code compat: --print makes output non-interactive
                output_format = CliOutputFormat::Text;
                index += 1;
            }
            "--resume" if rest.is_empty() => {
                rest.push("--resume".to_string());
                index += 1;
            }
            flag if rest.is_empty() && flag.starts_with("--resume=") => {
                rest.push("--resume".to_string());
                rest.push(flag[9..].to_string());
                index += 1;
            }
            "--allowedTools" | "--allowed-tools" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --allowedTools".to_string())?;
                allowed_tool_values.push(value.clone());
                index += 2;
            }
            flag if flag.starts_with("--allowedTools=") => {
                allowed_tool_values.push(flag[15..].to_string());
                index += 1;
            }
            flag if flag.starts_with("--allowed-tools=") => {
                allowed_tool_values.push(flag[16..].to_string());
                index += 1;
            }
            other if rest.is_empty() && other.starts_with('-') => {
                return Err(format_unknown_option(other));
            }
            other => {
                rest.push(other.to_string());
                index += 1;
            }
        }
    }

    if wants_help {
        return Ok(CliAction::Help);
    }

    if wants_version {
        return Ok(CliAction::Version);
    }

    let allowed_tools = normalize_allowed_tools(&allowed_tool_values)?;

    if rest.is_empty() {
        let permission_mode = permission_mode_override.unwrap_or_else(default_permission_mode);
        return Ok(CliAction::Repl {
            model,
            allowed_tools,
            permission_mode,
        });
    }
    if rest.first().map(String::as_str) == Some("--resume") {
        return parse_resume_args(&rest[1..]);
    }
    if let Some(action) = parse_single_word_command_alias(&rest, &model, permission_mode_override) {
        return action;
    }

    let permission_mode = permission_mode_override.unwrap_or_else(default_permission_mode);

    match rest[0].as_str() {
        "dump-manifests" => Ok(CliAction::DumpManifests),
        "bootstrap-plan" => Ok(CliAction::BootstrapPlan),
        "agents" => Ok(CliAction::Agents {
            args: join_optional_args(&rest[1..]),
        }),
        "mcp" => Ok(CliAction::Mcp {
            args: join_optional_args(&rest[1..]),
        }),
        "skills" | "skill" => Ok(CliAction::Skills {
            args: join_optional_args(&rest[1..]),
        }),
        "system-prompt" => parse_system_prompt_args(&rest[1..]),
        "providers" => Ok(CliAction::Providers),
        "experimental" => Ok(CliAction::Experimental {
            mode: join_optional_args(&rest[1..]),
        }),
        "lean" => Ok(CliAction::Lean {
            mode: join_optional_args(&rest[1..]),
        }),
        "lean-gain" => Ok(CliAction::LeanGain),
        "lean-help" => Ok(CliAction::LeanHelp),
        "login" => Ok(CliAction::Login),
        "logout" => Ok(CliAction::Logout),
        "init" => Ok(CliAction::Init),
        "setup" => Ok(CliAction::Setup),
        "webui" => Ok(CliAction::WebUi),
        "prompt" => {
            let prompt = rest[1..].join(" ");
            if prompt.trim().is_empty() {
                return Err("prompt subcommand requires a prompt string".to_string());
            }
            Ok(CliAction::Prompt {
                prompt,
                model,
                output_format,
                allowed_tools,
                permission_mode,
            })
        }
        other if other.starts_with('/') => parse_direct_slash_cli_action(
            &rest,
            &model,
            permission_mode_override.unwrap_or_else(default_permission_mode),
        ),
        _other => Ok(CliAction::Prompt {
            prompt: rest.join(" "),
            model,
            output_format,
            allowed_tools,
            permission_mode,
        }),
    }
}

fn parse_single_word_command_alias(
    rest: &[String],
    model: &str,
    permission_mode_override: Option<PermissionMode>,
) -> Option<Result<CliAction, String>> {
    if rest.len() != 1 {
        return None;
    }

    match rest[0].as_str() {
        "help" => Some(Ok(CliAction::Help)),
        "version" => Some(Ok(CliAction::Version)),
        "status" => Some(Ok(CliAction::Status {
            model: model.to_string(),
            permission_mode: permission_mode_override.unwrap_or_else(default_permission_mode),
        })),
        "sandbox" => Some(Ok(CliAction::Sandbox)),
        "providers" => Some(Ok(CliAction::Providers)),
        "experimental" => Some(Ok(CliAction::Experimental { mode: None })),
        "lean" => Some(Ok(CliAction::Lean { mode: None })),
        "lean-gain" => Some(Ok(CliAction::LeanGain)),
        "lean-help" => Some(Ok(CliAction::LeanHelp)),
        other => bare_slash_command_guidance(other).map(Err),
    }
}

fn bare_slash_command_guidance(command_name: &str) -> Option<String> {
    if matches!(
        command_name,
        "dump-manifests"
            | "bootstrap-plan"
            | "agents"
            | "mcp"
            | "skills"
            | "system-prompt"
            | "login"
            | "logout"
            | "init"
            | "setup"
            | "webui"
            | "prompt"
    ) {
        return None;
    }
    let slash_command = slash_command_specs()
        .iter()
        .find(|spec| spec.name == command_name)?;
    let guidance = if slash_command.resume_supported {
        format!(
            "`claw {command_name}` is a slash command. Use `claw --resume SESSION.jsonl /{command_name}` or start `claw` and run `/{command_name}`."
        )
    } else {
        format!(
            "`claw {command_name}` is a slash command. Start `claw` and run `/{command_name}` inside the REPL."
        )
    };
    Some(guidance)
}

fn join_optional_args(args: &[String]) -> Option<String> {
    let joined = args.join(" ");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn parse_direct_slash_cli_action(
    rest: &[String],
    model: &str,
    permission_mode: PermissionMode,
) -> Result<CliAction, String> {
    let raw = rest.join(" ");
    match SlashCommand::parse(&raw) {
        Ok(Some(SlashCommand::Help)) => Ok(CliAction::Help),
        Ok(Some(SlashCommand::Status)) => Ok(CliAction::Status {
            model: model.to_string(),
            permission_mode,
        }),
        Ok(Some(SlashCommand::Agents { args })) => Ok(CliAction::Agents { args }),
        Ok(Some(SlashCommand::Mcp { action, target })) => Ok(CliAction::Mcp {
            args: match (action, target) {
                (None, None) => None,
                (Some(action), None) => Some(action),
                (Some(action), Some(target)) => Some(format!("{action} {target}")),
                (None, Some(target)) => Some(target),
            },
        }),
        Ok(Some(SlashCommand::Sandbox)) => Ok(CliAction::Sandbox),
        Ok(Some(SlashCommand::Providers { .. })) => Ok(CliAction::Providers),
        Ok(Some(SlashCommand::Experimental { mode })) => Ok(CliAction::Experimental { mode }),
        Ok(Some(SlashCommand::Theme { name })) => Ok(CliAction::Theme { name }),
        Ok(Some(SlashCommand::Lean { mode })) => Ok(CliAction::Lean { mode }),
        Ok(Some(SlashCommand::LeanGain)) => Ok(CliAction::LeanGain),
        Ok(Some(SlashCommand::LeanHelp)) => Ok(CliAction::LeanHelp),
        Ok(Some(SlashCommand::Skills { args })) => Ok(CliAction::Skills { args }),
        Ok(Some(SlashCommand::Map)) => Ok(CliAction::Map),
        Ok(Some(SlashCommand::Logout)) => Ok(CliAction::Logout),
        Ok(Some(SlashCommand::Unknown(name))) => Err(format_unknown_direct_slash_command(&name)),
        Ok(Some(command)) => Err({
            let _ = command;
            format!(
                "slash command {command_name} is interactive-only. Start `claw` and run it there, or use `claw --resume SESSION.jsonl {command_name}` / `claw --resume {latest} {command_name}` when the command is marked [resume] in /help.",
                command_name = rest[0],
                latest = LATEST_SESSION_REFERENCE,
            )
        }),
        Ok(None) => Err(format!("unknown subcommand: {}", rest[0])),
        Err(error) => Err(error.to_string()),
    }
}

fn format_unknown_option(option: &str) -> String {
    let mut message = format!("unknown option: {option}");
    if let Some(suggestion) = suggest_closest_term(option, CLI_OPTION_SUGGESTIONS) {
        message.push_str("\nDid you mean ");
        message.push_str(suggestion);
        message.push('?');
    }
    message.push_str("\nRun `claw --help` for usage.");
    message
}

fn format_unknown_direct_slash_command(name: &str) -> String {
    let mut message = format!("unknown slash command outside the REPL: /{name}");
    if let Some(suggestions) = render_suggestion_line("Did you mean", &suggest_slash_commands(name))
    {
        message.push('\n');
        message.push_str(&suggestions);
    }
    message.push_str("\nRun `claw --help` for CLI usage, or start `claw` and use /help.");
    message
}

fn format_unknown_slash_command(name: &str) -> String {
    let mut message = format!("Unknown slash command: /{name}");
    if let Some(suggestions) = render_suggestion_line("Did you mean", &suggest_slash_commands(name))
    {
        message.push('\n');
        message.push_str(&suggestions);
    }
    message.push_str("\n  Help             /help lists available slash commands");
    message
}

fn render_suggestion_line(label: &str, suggestions: &[String]) -> Option<String> {
    (!suggestions.is_empty()).then(|| format!("  {label:<16} {}", suggestions.join(", "),))
}

fn suggest_slash_commands(input: &str) -> Vec<String> {
    let mut candidates = slash_command_specs()
        .iter()
        .flat_map(|spec| {
            std::iter::once(spec.name)
                .chain(spec.aliases.iter().copied())
                .map(|name| format!("/{name}"))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    candidates.sort();
    candidates.dedup();
    let candidate_refs = candidates.iter().map(String::as_str).collect::<Vec<_>>();
    ranked_suggestions(input.trim_start_matches('/'), &candidate_refs)
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn suggest_closest_term<'a>(input: &str, candidates: &'a [&'a str]) -> Option<&'a str> {
    ranked_suggestions(input, candidates).into_iter().next()
}

fn ranked_suggestions<'a>(input: &str, candidates: &'a [&'a str]) -> Vec<&'a str> {
    let normalized_input = input.trim_start_matches('/').to_ascii_lowercase();
    let mut ranked = candidates
        .iter()
        .filter_map(|candidate| {
            let normalized_candidate = candidate.trim_start_matches('/').to_ascii_lowercase();
            let distance = levenshtein_distance(&normalized_input, &normalized_candidate);
            let prefix_bonus = usize::from(
                !(normalized_candidate.starts_with(&normalized_input)
                    || normalized_input.starts_with(&normalized_candidate)),
            );
            let score = distance + prefix_bonus;
            (score <= 4).then_some((score, *candidate))
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| left.cmp(right).then_with(|| left.1.cmp(right.1)));
    ranked
        .into_iter()
        .map(|(_, candidate)| candidate)
        .take(3)
        .collect()
}

fn levenshtein_distance(left: &str, right: &str) -> usize {
    if left.is_empty() {
        return right.chars().count();
    }
    if right.is_empty() {
        return left.chars().count();
    }

    let right_chars = right.chars().collect::<Vec<_>>();
    let mut previous = (0..=right_chars.len()).collect::<Vec<_>>();
    let mut current = vec![0; right_chars.len() + 1];

    for (left_index, left_char) in left.chars().enumerate() {
        current[0] = left_index + 1;
        for (right_index, right_char) in right_chars.iter().enumerate() {
            let substitution_cost = usize::from(left_char != *right_char);
            current[right_index + 1] = (previous[right_index + 1] + 1)
                .min(current[right_index] + 1)
                .min(previous[right_index] + substitution_cost);
        }
        previous.clone_from(&current);
    }

    previous[right_chars.len()]
}

fn resolve_model_alias(model: &str) -> &str {
    match model {
        "opus" => "claude-opus-4-6",
        "sonnet" => "claude-sonnet-4-6",
        "haiku" => "claude-haiku-4-5-20251213",
        _ => model,
    }
}

fn normalize_allowed_tools(values: &[String]) -> Result<Option<AllowedToolSet>, String> {
    if values.is_empty() {
        return Ok(None);
    }
    current_tool_registry()?.normalize_allowed_tools(values)
}

fn current_tool_registry() -> Result<GlobalToolRegistry, String> {
    let cwd = env::current_dir().map_err(|error| error.to_string())?;
    let loader = ConfigLoader::default_for(&cwd);
    let runtime_config = loader.load().map_err(|error| error.to_string())?;
    let state = build_runtime_plugin_state_with_loader(&cwd, &loader, &runtime_config)
        .map_err(|error| error.to_string())?;
    let registry = state.tool_registry.clone();
    if let Some(mcp_state) = state.mcp_state {
        mcp_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .shutdown()
            .map_err(|error| error.to_string())?;
    }
    Ok(registry)
}

fn parse_permission_mode_arg(value: &str) -> Result<PermissionMode, String> {
    normalize_permission_mode(value)
        .ok_or_else(|| {
            format!(
                "unsupported permission mode '{value}'. Use read-only, workspace-write, or danger-full-access."
            )
        })
        .map(permission_mode_from_label)
}

fn saved_terminal_theme_path() -> io::Result<PathBuf> {
    let cwd = env::current_dir()?;
    Ok(ConfigLoader::default_for(&cwd).config_home().join("terminal-theme"))
}
fn read_saved_terminal_theme(path: &Path) -> Option<TerminalTheme> {
    fs::read_to_string(path).ok().and_then(|value| TerminalTheme::parse(&value))
}
fn save_terminal_theme(path: &Path, theme: TerminalTheme) -> io::Result<()> {
    use std::io::Write as _;
    let parent = path.parent().ok_or_else(|| io::Error::other("theme settings have no parent directory"))?;
    fs::create_dir_all(parent)?;
    let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let temporary = parent.join(format!(".terminal-theme-{}-{unique}.tmp", std::process::id()));
    let result = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
        let mut file = options.open(&temporary)?;
        writeln!(file, "{}", theme.as_str())?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() { let _ = fs::remove_file(&temporary); }
    result
}

fn parse_terminal_theme_arg(value: &str) -> Result<TerminalTheme, String> {
    TerminalTheme::parse(value)
        .ok_or_else(|| format!("unsupported theme '{value}'. Use clawie1, chrome, classic, clawie-red, ocean, mint, or lavender."))
}

fn permission_mode_from_label(mode: &str) -> PermissionMode {
    match mode {
        "read-only" => PermissionMode::ReadOnly,
        "workspace-write" => PermissionMode::WorkspaceWrite,
        "danger-full-access" => PermissionMode::DangerFullAccess,
        other => panic!("unsupported permission mode label: {other}"),
    }
}

fn permission_mode_from_resolved(mode: ResolvedPermissionMode) -> PermissionMode {
    match mode {
        ResolvedPermissionMode::ReadOnly => PermissionMode::ReadOnly,
        ResolvedPermissionMode::WorkspaceWrite => PermissionMode::WorkspaceWrite,
        ResolvedPermissionMode::DangerFullAccess => PermissionMode::DangerFullAccess,
    }
}

fn default_permission_mode() -> PermissionMode {
    env::var("RUSTY_CLAUDE_PERMISSION_MODE")
        .ok()
        .as_deref()
        .and_then(normalize_permission_mode)
        .map(permission_mode_from_label)
        .or_else(config_permission_mode_for_current_dir)
        .unwrap_or_else(|| {
            if agentic_enabled() {
                PermissionMode::DangerFullAccess
            } else {
                PermissionMode::WorkspaceWrite
            }
        })
}

fn default_model_for_current_dir() -> String {
    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(_) => return DEFAULT_MODEL.to_string(),
    };
    let loader = ConfigLoader::default_for(&cwd);
    let runtime_config = match loader.load() {
        Ok(config) => config,
        Err(_) => return fallback_model_for_preference(provider_preference_from_env()).to_string(),
    };

    if let Some(model) = runtime_config.model() {
        if let Some(candidate) = runtime_config
            .resolve_model_connection_candidates(model)
            .first()
        {
            return resolve_model_alias(&candidate.model).to_string();
        }
        return resolve_model_alias(model).to_string();
    }
    if let Some(model_name) = runtime_config.model_connections().default_model_name() {
        if let Some(candidate) = runtime_config
            .resolve_model_connection_candidates(model_name)
            .first()
        {
            return resolve_model_alias(&candidate.model).to_string();
        }
        return resolve_model_alias(model_name).to_string();
    }

    fallback_model_for_preference(provider_preference_from_env().or_else(|| {
        runtime_config
            .provider()
            .and_then(parse_provider_preference)
    }))
    .to_string()
}

fn shared_model_setting() -> Option<String> {
    let path = runtime::default_config_home().join("settings.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
        .and_then(|settings| {
            settings
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(|model| resolve_model_alias(model).to_string())
        })
}

fn persist_shared_model_setting(model: &str) -> io::Result<()> {
    let config_home = runtime::default_config_home();
    fs::create_dir_all(&config_home)?;
    let path = config_home.join("settings.json");
    let mut settings = fs::read_to_string(&path)
        .ok()
        .and_then(|content| {
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&content).ok()
        })
        .unwrap_or_default();
    settings.insert("model".to_string(), json!(model));
    fs::write(
        &path,
        serde_json::to_string_pretty(&serde_json::Value::Object(settings))?,
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn fallback_model_for_preference(preference: Option<ProviderKind>) -> &'static str {
    match preference {
        Some(ProviderKind::Anthropic) => DEFAULT_ANTHROPIC_MODEL,
        Some(ProviderKind::Xai) => DEFAULT_XAI_MODEL,
        Some(ProviderKind::OpenAi) => default_model_for_provider(ProviderKind::OpenAi),
        Some(ProviderKind::Gemini) => "gemini-1.5-pro",
        Some(ProviderKind::Kimi) => "moonshot-v1-auto",
        None => DEFAULT_MODEL,
    }
}

fn sync_provider_preference_for_current_dir() {
    if provider_preference_from_env().is_some() {
        return;
    }
    let Ok(cwd) = env::current_dir() else {
        return;
    };
    let loader = ConfigLoader::default_for(&cwd);
    let Ok(runtime_config) = loader.load() else {
        return;
    };
    let Some(provider) = runtime_config.provider() else {
        return;
    };
    env::set_var(PROVIDER_PREFERENCE_ENV, provider);
}

fn config_permission_mode_for_current_dir() -> Option<PermissionMode> {
    let cwd = env::current_dir().ok()?;
    let loader = ConfigLoader::default_for(&cwd);
    loader
        .load()
        .ok()?
        .permission_mode()
        .map(permission_mode_from_resolved)
}

fn filter_tool_specs(
    tool_registry: &GlobalToolRegistry,
    allowed_tools: Option<&AllowedToolSet>,
) -> Vec<ToolDefinition> {
    tool_registry.definitions(allowed_tools)
}

fn parse_system_prompt_args(args: &[String]) -> Result<CliAction, String> {
    let mut cwd = env::current_dir().map_err(|error| error.to_string())?;
    let mut date = DEFAULT_DATE.to_string();
    let mut index = 0;

    while index < args.len() {
        match args[index].as_str() {
            "--cwd" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --cwd".to_string())?;
                cwd = PathBuf::from(value);
                index += 2;
            }
            "--date" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --date".to_string())?;
                date.clone_from(value);
                index += 2;
            }
            other => return Err(format!("unknown system-prompt option: {other}")),
        }
    }

    Ok(CliAction::PrintSystemPrompt { cwd, date })
}

fn parse_resume_args(args: &[String]) -> Result<CliAction, String> {
    let (session_path, command_tokens): (PathBuf, &[String]) = match args.first() {
        None => (PathBuf::from(LATEST_SESSION_REFERENCE), &[]),
        Some(first) if looks_like_slash_command_token(first) => {
            (PathBuf::from(LATEST_SESSION_REFERENCE), args)
        }
        Some(first) => (PathBuf::from(first), &args[1..]),
    };
    let mut commands = Vec::new();
    let mut current_command = String::new();

    for token in command_tokens {
        if token.trim_start().starts_with('/') {
            if resume_command_can_absorb_token(&current_command, token) {
                current_command.push(' ');
                current_command.push_str(token);
                continue;
            }
            if !current_command.is_empty() {
                commands.push(current_command);
            }
            current_command = String::from(token.as_str());
            continue;
        }

        if current_command.is_empty() {
            return Err("--resume trailing arguments must be slash commands".to_string());
        }

        current_command.push(' ');
        current_command.push_str(token);
    }

    if !current_command.is_empty() {
        commands.push(current_command);
    }

    Ok(CliAction::ResumeSession {
        session_path,
        commands,
    })
}

fn resume_command_can_absorb_token(current_command: &str, token: &str) -> bool {
    matches!(
        SlashCommand::parse(current_command),
        Ok(Some(SlashCommand::Export { path: None }))
    ) && !looks_like_slash_command_token(token)
}

fn looks_like_slash_command_token(token: &str) -> bool {
    let trimmed = token.trim_start();
    let Some(name) = trimmed.strip_prefix('/').and_then(|value| {
        value
            .split_whitespace()
            .next()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }) else {
        return false;
    };

    slash_command_specs()
        .iter()
        .any(|spec| spec.name == name || spec.aliases.contains(&name))
}

fn dump_manifests() {
    let workspace_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let paths = UpstreamPaths::from_workspace_dir(&workspace_dir);
    match extract_manifest(&paths) {
        Ok(manifest) => {
            println!("commands: {}", manifest.commands.entries().len());
            println!("tools: {}", manifest.tools.entries().len());
            println!("bootstrap phases: {}", manifest.bootstrap.phases().len());
        }
        Err(error) => {
            eprintln!("failed to extract manifests: {error}");
            std::process::exit(1);
        }
    }
}

fn print_bootstrap_plan() {
    for phase in runtime::BootstrapPlan::claude_code_default().phases() {
        println!("- {phase:?}");
    }
}

fn default_oauth_config() -> OAuthConfig {
    OAuthConfig {
        client_id: String::from("9d1c250a-e61b-44d9-88ed-5944d1962f5e"),
        authorize_url: String::from("https://platform.claude.com/oauth/authorize"),
        token_url: String::from("https://platform.claude.com/v1/oauth/token"),
        callback_port: None,
        manual_redirect_url: None,
        scopes: vec![
            String::from("user:profile"),
            String::from("user:inference"),
            String::from("user:sessions:claude_code"),
        ],
    }
}

fn run_login() -> Result<(), Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;
    let config = ConfigLoader::default_for(&cwd).load()?;
    let default_oauth = default_oauth_config();
    let oauth = config.oauth().unwrap_or(&default_oauth);
    let callback_port = oauth.callback_port.unwrap_or(DEFAULT_OAUTH_CALLBACK_PORT);
    let redirect_uri = runtime::loopback_redirect_uri(callback_port);
    let pkce = generate_pkce_pair()?;
    let state = generate_state()?;
    let authorize_url =
        OAuthAuthorizationRequest::from_config(oauth, redirect_uri.clone(), state.clone(), &pkce)
            .build_url();

    println!("Starting Claude OAuth login...");
    println!("Listening for callback on {redirect_uri}");
    if let Err(error) = open_browser(&authorize_url) {
        eprintln!("warning: failed to open browser automatically: {error}");
        println!("Open this URL manually:\n{authorize_url}");
    }

    let callback = wait_for_oauth_callback(callback_port)?;
    if let Some(error) = callback.error {
        let description = callback
            .error_description
            .unwrap_or_else(|| "authorization failed".to_string());
        return Err(io::Error::other(format!("{error}: {description}")).into());
    }
    let code = callback.code.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "callback did not include code")
    })?;
    let returned_state = callback.state.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "callback did not include state")
    })?;
    if returned_state != state {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "oauth state mismatch").into());
    }

    let client = AnthropicClient::from_auth(AuthSource::None).with_base_url(api::read_base_url());
    let exchange_request =
        OAuthTokenExchangeRequest::from_config(oauth, code, state, pkce.verifier, redirect_uri);
    let runtime = tokio::runtime::Runtime::new()?;
    let token_set = runtime.block_on(client.exchange_oauth_code(oauth, &exchange_request))?;
    save_oauth_credentials(&runtime::OAuthTokenSet {
        access_token: token_set.access_token,
        refresh_token: token_set.refresh_token,
        expires_at: token_set.expires_at,
        scopes: token_set.scopes,
    })?;
    println!("Claude OAuth login complete.");
    Ok(())
}

fn run_logout() -> Result<(), Box<dyn std::error::Error>> {
    clear_oauth_credentials()?;
    println!("Claude OAuth credentials cleared.");
    let provider_env_path = provider_env_file_path();
    if provider_env_path.exists() {
        fs::remove_file(&provider_env_path)?;
        println!(
            "Launcher provider env cleared from {}.",
            provider_env_path.display()
        );
    }
    if let Some(path) = setup_wizard::clear_provider_settings()? {
        println!("Provider settings cleared from {}.", path.display());
    }
    restart_onboarding_after_logout()?;
    Ok(())
}

fn restart_onboarding_after_logout() -> Result<(), Box<dyn std::error::Error>> {
    if io::stdin().is_terminal() {
        println!("Restarting Clawie onboarding...");
        setup_wizard::run_setup_wizard()?;
    } else {
        println!(
            "Clawie onboarding skipped because this logout is not running in an interactive terminal."
        );
        println!("Run `claw setup` to start onboarding.");
    }
    Ok(())
}

fn open_browser(url: &str) -> io::Result<()> {
    let commands = if cfg!(target_os = "macos") {
        vec![("open", vec![url])]
    } else if cfg!(target_os = "windows") {
        vec![("cmd", vec!["/C", "start", "", url])]
    } else {
        vec![("xdg-open", vec![url])]
    };
    for (program, args) in commands {
        match Command::new(program).args(args).spawn() {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no supported browser opener command found",
    ))
}

fn wait_for_oauth_callback(
    port: u16,
) -> Result<runtime::OAuthCallbackParams, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let (mut stream, _) = listener.accept()?;
    let mut buffer = [0_u8; 4096];
    let bytes_read = stream.read(&mut buffer)?;
    let request = String::from_utf8_lossy(&buffer[..bytes_read]);
    let request_line = request.lines().next().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing callback request line")
    })?;
    let target = request_line.split_whitespace().nth(1).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "missing callback request target",
        )
    })?;
    let callback = parse_oauth_callback_request_target(target)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let body = if callback.error.is_some() {
        "Claude OAuth login failed. You can close this window."
    } else {
        "Claude OAuth login succeeded. You can close this window."
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(response.as_bytes())?;
    Ok(callback)
}

fn print_system_prompt(cwd: PathBuf, date: String) {
    match load_system_prompt(cwd, date, env::consts::OS, "unknown") {
        Ok(sections) => println!("{}", sections.join("\n\n")),
        Err(error) => {
            eprintln!("failed to build system prompt: {error}");
            std::process::exit(1);
        }
    }
}

fn print_version() {
    println!("{}", render_version_report());
}

fn resume_session(session_path: &Path, commands: &[String]) {
    let resolved_path = if session_path.exists() {
        session_path.to_path_buf()
    } else {
        match resolve_session_reference(&session_path.display().to_string()) {
            Ok(handle) => handle.path,
            Err(error) => {
                eprintln!("failed to restore session: {error}");
                std::process::exit(1);
            }
        }
    };

    let session = match Session::load_from_path(&resolved_path) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("failed to restore session: {error}");
            std::process::exit(1);
        }
    };

    if commands.is_empty() {
        println!(
            "Restored session from {} ({} messages).",
            resolved_path.display(),
            session.messages.len()
        );
        return;
    }

    let mut session = session;
    for raw_command in commands {
        let command = match SlashCommand::parse(raw_command) {
            Ok(Some(command)) => command,
            Ok(None) => {
                eprintln!("unsupported resumed command: {raw_command}");
                std::process::exit(2);
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(2);
            }
        };
        match run_resume_command(&resolved_path, &session, &command) {
            Ok(ResumeCommandOutcome {
                session: next_session,
                message,
            }) => {
                session = next_session;
                if let Some(message) = message {
                    println!("{message}");
                }
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(2);
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ResumeCommandOutcome {
    session: Session,
    message: Option<String>,
}

#[derive(Debug, Clone)]
struct StatusContext {
    cwd: PathBuf,
    session_path: Option<PathBuf>,
    loaded_config_files: usize,
    discovered_config_files: usize,
    memory_file_count: usize,
    project_root: Option<PathBuf>,
    git_branch: Option<String>,
    git_summary: GitWorkspaceSummary,
    sandbox_status: runtime::SandboxStatus,
}

#[derive(Debug, Clone, Copy)]
struct StatusUsage {
    message_count: usize,
    turns: u32,
    latest: TokenUsage,
    cumulative: TokenUsage,
    estimated_tokens: usize,
}

#[allow(clippy::struct_field_names)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct GitWorkspaceSummary {
    changed_files: usize,
    staged_files: usize,
    unstaged_files: usize,
    untracked_files: usize,
    conflicted_files: usize,
}

impl GitWorkspaceSummary {
    fn is_clean(self) -> bool {
        self.changed_files == 0
    }

    fn headline(self) -> String {
        if self.is_clean() {
            "clean".to_string()
        } else {
            let mut details = Vec::new();
            if self.staged_files > 0 {
                details.push(format!("{} staged", self.staged_files));
            }
            if self.unstaged_files > 0 {
                details.push(format!("{} unstaged", self.unstaged_files));
            }
            if self.untracked_files > 0 {
                details.push(format!("{} untracked", self.untracked_files));
            }
            if self.conflicted_files > 0 {
                details.push(format!("{} conflicted", self.conflicted_files));
            }
            format!(
                "dirty · {} files · {}",
                self.changed_files,
                details.join(", ")
            )
        }
    }
}

#[cfg(test)]
fn format_unknown_slash_command_message(name: &str) -> String {
    let suggestions = suggest_slash_commands(name);
    if suggestions.is_empty() {
        format!("unknown slash command: /{name}. Use /help to list available commands.")
    } else {
        format!(
            "unknown slash command: /{name}. Did you mean {}? Use /help to list available commands.",
            suggestions.join(", ")
        )
    }
}

fn format_model_report(model: &str, message_count: usize, turns: u32) -> String {
    format!(
        "Model
  Current model    {model}
  Session messages {message_count}
  Session turns    {turns}

Usage
  Inspect current model with /model
  Model switching is disabled in Clawie"
    )
}

fn format_model_switch_report(previous: &str, next: &str, message_count: usize) -> String {
    format!(
        "Model updated
  Previous         {previous}
  Current          {next}
  Preserved msgs   {message_count}"
    )
}

fn format_providers_report() -> String {
    let mut lines = vec![
        "Providers".to_string(),
        "  Switch models with /model <name> or --model <name>".to_string(),
        "  Set provider preference with config `provider` or env `CLAW_PROVIDER`".to_string(),
        "  Custom models can be added through settings.json `model_list`".to_string(),
        "".to_string(),
        format!(
            "  {:<10} {:<32} {:<8} {:<8} {:<9} {:<6} {:<11} {}",
            "Provider", "Model", "Context", "MaxOut", "Thinking", "Image", "Auth", "Base URL"
        ),
    ];
    if let Some(preference) = provider_preference_from_env() {
        lines.insert(
            3,
            format!(
                "  Active preference {} default-model={}",
                provider_label(preference),
                default_model_for_provider(preference)
            ),
        );
    }

    for model in builtin_model_definitions() {
        let auth = if env::var(model.auth_env).is_ok_and(|value| !value.is_empty()) {
            model.auth_env.to_string()
        } else {
            format!("missing:{}", model.auth_env)
        };
        lines.push(format!(
            "  {:<10} {:<32} {:<8} {:<8} {:<9} {:<6} {:<11} {}",
            provider_label(model.provider),
            model.model,
            format_token_count(model.context_window),
            format_token_count(model.max_output_tokens),
            yes_no(model.reasoning),
            yes_no(model.images),
            auth,
            model.default_base_url
        ));
    }

    if let Ok(cwd) = env::current_dir() {
        if let Ok(config) = ConfigLoader::default_for(cwd).load() {
            if !config.model_connections().is_empty() {
                lines.push("".to_string());
                lines.push("Configured model_list".to_string());
                for entry in config.model_connections().models() {
                    lines.push(format_configured_model_report(entry));
                }
            }
        }
    }

    lines.join("\n")
}

fn format_configured_model_report(entry: &ModelConnectionDefinition) -> String {
    let provider = entry
        .provider
        .clone()
        .or_else(|| parse_model_ref(&entry.model, None).map(|(provider, _)| provider))
        .unwrap_or_else(|| "custom".to_string());
    let auth = entry
        .api_key
        .as_deref()
        .map(|value| {
            if resolve_config_value(value).is_some() {
                "configured"
            } else {
                "missing"
            }
        })
        .unwrap_or("env/default");
    format!(
        "  {:<10} {:<32} {:<8} {:<8} {:<9} {:<6} {:<11} {}",
        provider,
        format!("{} -> {}", entry.model_name, entry.model),
        entry
            .context_window
            .map(format_token_count)
            .unwrap_or_else(|| "-".to_string()),
        entry
            .max_tokens
            .map(format_token_count)
            .unwrap_or_else(|| "-".to_string()),
        entry.reasoning.map(yes_no).unwrap_or("-"),
        yes_no(entry.input.iter().any(|value| value == "image")),
        auth,
        entry.api_base.as_deref().unwrap_or("-")
    )
}

fn format_token_count(count: u32) -> String {
    if count >= 1_000_000 {
        let millions = count as f64 / 1_000_000.0;
        if count % 1_000_000 == 0 {
            format!("{}M", count / 1_000_000)
        } else {
            format!("{millions:.1}M")
        }
    } else if count >= 1_000 {
        if count % 1_000 == 0 {
            format!("{}K", count / 1_000)
        } else {
            format!("{:.1}K", count as f64 / 1_000.0)
        }
    } else {
        count.to_string()
    }
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn print_providers_report() {
    println!("{}", format_providers_report());
}

fn provider_label(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Anthropic => "Anthropic",
        ProviderKind::OpenAi => "OpenAI",
        ProviderKind::Xai => "xAI",
        ProviderKind::Gemini => "Gemini",
        ProviderKind::Kimi => "Kimi",
    }
}

fn provider_kind_from_name(provider: &str) -> Option<ProviderKind> {
    parse_provider_preference(provider)
}

fn provider_api_from_name(api: &str) -> Option<ProviderApi> {
    match api.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "messages" | "anthropic_messages" => Some(ProviderApi::Messages),
        "chat_completions" | "openai_completions" => Some(ProviderApi::ChatCompletions),
        "responses" | "openai_responses" => Some(ProviderApi::Responses),
        "responses_websocket" | "openai_responses_websocket" => {
            Some(ProviderApi::ResponsesWebSocket)
        }
        _ => None,
    }
}

fn resolve_config_value(value: &str) -> Option<String> {
    if let Some(command) = value.strip_prefix('!') {
        return resolve_config_command(command);
    }
    resolve_config_template(value)
}

fn resolve_config_command(command: &str) -> Option<String> {
    let output = if cfg!(windows) {
        Command::new("cmd").args(["/C", command]).output().ok()?
    } else {
        Command::new("sh").args(["-lc", command]).output().ok()?
    };
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn resolve_config_template(value: &str) -> Option<String> {
    let mut resolved = String::new();
    let chars = value.chars().collect::<Vec<_>>();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '$' {
            resolved.push(chars[index]);
            index += 1;
            continue;
        }
        let Some(next) = chars.get(index + 1).copied() else {
            resolved.push('$');
            index += 1;
            continue;
        };
        if next == '$' || next == '!' {
            resolved.push(next);
            index += 2;
            continue;
        }
        if next == '{' {
            let mut end = index + 2;
            while end < chars.len() && chars[end] != '}' {
                end += 1;
            }
            if end >= chars.len() {
                resolved.push('$');
                index += 1;
                continue;
            }
            let name = chars[index + 2..end].iter().collect::<String>();
            resolved.push_str(&env::var(name).ok()?);
            index = end + 1;
            continue;
        }
        let mut end = index + 1;
        while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
            end += 1;
        }
        if end == index + 1 {
            resolved.push('$');
            index += 1;
            continue;
        }
        let name = chars[index + 1..end].iter().collect::<String>();
        resolved.push_str(&env::var(name).ok()?);
        index = end;
    }
    Some(resolved)
}

fn resolve_config_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(key, value)| {
            resolve_config_value(value).map(|resolved| (key.clone(), resolved))
        })
        .collect()
}

fn configured_model_connection(
    model: &str,
) -> Option<(String, ProviderSelection, ProviderConnectionOptions)> {
    let cwd = env::current_dir().ok()?;
    let config = ConfigLoader::default_for(cwd).load().ok()?;
    let candidate = config
        .resolve_model_connection_candidates(model)
        .into_iter()
        .next()?;
    let entry = config.model_connections().models().iter().find(|entry| {
        entry.model_name == model
            || entry.model == model
            || entry.model_name == candidate.source
            || entry.model == candidate.source
    });
    let provider = entry
        .and_then(|entry| entry.provider.as_deref())
        .unwrap_or(&candidate.provider);
    let kind = provider_kind_from_name(provider)?;
    let default_api = api::definition_for_provider(kind).default_api;
    let api = entry
        .and_then(|entry| entry.api.as_deref())
        .and_then(provider_api_from_name)
        .unwrap_or(default_api);
    let provider_metadata = metadata_for_configured_provider_model(provider, &candidate.model);
    let api_key = entry
        .and_then(|entry| entry.api_key.as_deref())
        .and_then(resolve_config_value)
        .or_else(|| {
            provider_metadata
                .as_ref()
                .and_then(|metadata| env::var(metadata.auth_env).ok())
                .filter(|value| !value.trim().is_empty())
        });
    let base_url = entry.and_then(|entry| entry.api_base.clone()).or_else(|| {
        provider_metadata.as_ref().map(|metadata| {
            env::var(metadata.base_url_env)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| metadata.default_base_url.to_string())
        })
    });
    let mut headers = entry
        .map(|entry| resolve_config_headers(&entry.headers))
        .unwrap_or_default();
    if entry.and_then(|entry| entry.auth_header).unwrap_or(false) {
        if let Some(api_key) = &api_key {
            headers.insert("Authorization".to_string(), format!("Bearer {api_key}"));
        }
    }
    let (credential_provider, credential_env_vars) =
        credential_override_for_metadata(provider_metadata.as_ref());
    Some((
        candidate.model,
        ProviderSelection { kind, api },
        ProviderConnectionOptions {
            api_key,
            base_url,
            headers,
            anthropic_auth: None,
            allow_provider_mismatch: true,
            credential_provider,
            credential_env_vars,
        },
    ))
}

fn metadata_for_configured_provider_model(
    provider: &str,
    model: &str,
) -> Option<api::ProviderMetadata> {
    metadata_for_model(&format!("{provider}/{model}")).or_else(|| metadata_for_model(model))
}

fn credential_override_for_metadata(
    metadata: Option<&api::ProviderMetadata>,
) -> (Option<&'static str>, Option<&'static [&'static str]>) {
    match metadata.map(|metadata| metadata.auth_env) {
        Some("DASHSCOPE_API_KEY") => (Some("DashScope"), Some(&["DASHSCOPE_API_KEY"])),
        _ => (None, None),
    }
}

fn provider_env_file_path() -> PathBuf {
    env::var_os("CLAW_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".claw")))
        .unwrap_or_else(|| PathBuf::from(".claw"))
        .join("launcher-provider.env")
}

fn load_terminal_user_name() -> Option<String> {
    env::var("CLAWIE_USER_NAME")
        .ok()
        .or_else(|| env::var("USER").ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn experimental_env_file_path() -> PathBuf {
    env::var_os("CLAW_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".claw")))
        .unwrap_or_else(|| PathBuf::from(".claw"))
        .join("experimental.env")
}

fn experimental_uninterrupted_enabled() -> bool {
    let path = experimental_env_file_path();
    fs::read_to_string(path)
        .ok()
        .is_some_and(|contents| contents.contains("CLAWIE_EXPERIMENTAL_UNINTERRUPTED=1"))
}

fn persist_experimental_uninterrupted(enabled: bool) -> io::Result<PathBuf> {
    let path = experimental_env_file_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let contents = if enabled {
        "export CLAWIE_EXPERIMENTAL_UNINTERRUPTED=1\n".to_string()
    } else {
        "export CLAWIE_EXPERIMENTAL_UNINTERRUPTED=0\n".to_string()
    };
    fs::write(&path, contents)?;
    Ok(path)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn upsert_export_line(contents: &str, key: &str, value: &str) -> String {
    let export_line = format!("export {key}={}", shell_quote(value));
    let mut replaced = false;
    let mut lines = contents
        .lines()
        .map(|line| {
            if line.trim_start().starts_with(&format!("export {key}=")) {
                replaced = true;
                export_line.clone()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>();

    if !replaced {
        lines.push(export_line);
    }

    let mut output = lines.join("\n");
    output.push('\n');
    output
}

fn persist_provider_api_key(env_name: &str, api_key: &str) -> io::Result<PathBuf> {
    let path = provider_env_file_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let existing = fs::read_to_string(&path).unwrap_or_default();
    let updated = upsert_export_line(&existing, env_name, api_key);
    fs::write(&path, updated)?;
    Ok(path)
}

fn prompt_for_api_key(provider: &str, env_name: &str) -> io::Result<Option<String>> {
    print!("{provider} API key required for this model. Paste {env_name}: ");
    io::stdout().flush()?;

    let mut value = String::new();
    if io::stdin().read_line(&mut value)? == 0 {
        return Ok(None);
    }

    let trimmed = value.trim().to_string();
    if trimmed.is_empty() {
        return Ok(None);
    }

    Ok(Some(trimmed))
}

fn ensure_provider_credentials_for_model(model: &str) -> Result<bool, Box<dyn std::error::Error>> {
    if model_uses_codex_cli(model) {
        return Ok(true);
    }

    if let Some((request_model, selection, options)) = configured_model_connection(model) {
        if ProviderClient::from_model_with_selection_and_options(&request_model, selection, options)
            .is_ok()
        {
            return Ok(true);
        }
    }

    if ProviderClient::from_model(model).is_ok() {
        return Ok(true);
    }

    let Some(metadata) = metadata_for_model(model) else {
        return Ok(true);
    };

    let provider = provider_label(metadata.provider);
    let Some(api_key) = prompt_for_api_key(provider, metadata.auth_env)? else {
        println!("Model switch cancelled. No API key was provided.");
        return Ok(false);
    };

    env::set_var(metadata.auth_env, &api_key);
    let saved_path = persist_provider_api_key(metadata.auth_env, &api_key)?;
    println!("Saved {provider} credentials to {}", saved_path.display());
    Ok(true)
}

fn format_permissions_report(mode: &str) -> String {
    let modes = [
        ("read-only", "Read/search tools only", mode == "read-only"),
        (
            "workspace-write",
            "Edit files inside the workspace",
            mode == "workspace-write",
        ),
        (
            "danger-full-access",
            "Unrestricted tool access",
            mode == "danger-full-access",
        ),
    ]
    .into_iter()
    .map(|(name, description, is_current)| {
        let marker = if is_current {
            "● current"
        } else {
            "○ available"
        };
        format!("  {name:<18} {marker:<11} {description}")
    })
    .collect::<Vec<_>>()
    .join(
        "
",
    );

    format!(
        "Permissions
  Active mode      {mode}
  Mode status      live session default

Modes
{modes}

Usage
  Inspect current mode with /permissions
  Switch modes with /permissions <mode>"
    )
}

fn format_permissions_switch_report(previous: &str, next: &str) -> String {
    format!(
        "Permissions updated
  Result           mode switched
  Previous mode    {previous}
  Active mode      {next}
  Applies to       subsequent tool calls
  Usage            /permissions to inspect current mode"
    )
}

fn format_theme_report(theme: TerminalTheme) -> String {
    let themes = [
        TerminalTheme::Emoji,
        TerminalTheme::Chrome,
        TerminalTheme::Classic,
        TerminalTheme::ClawieRed,
        TerminalTheme::Ocean,
        TerminalTheme::Mint,
        TerminalTheme::Lavender,
    ]
    .into_iter()
    .map(|candidate| {
        let marker = if candidate == theme {
            "● current"
        } else {
            "○ available"
        };
        format!(
            "  {:<10} {:<11} {}",
            candidate.as_str(),
            marker,
            candidate.description()
        )
    })
    .collect::<Vec<_>>()
    .join("\n");

    format!(
        "Theme
  Active design    {theme}

Designs
{themes}

Usage
  Inspect current theme with /theme
  Switch themes with /theme <clawie1|chrome|classic|clawie-red|ocean|mint|lavender>",
        theme = theme.as_str()
    )
}

fn format_theme_switch_report(previous: TerminalTheme, next: TerminalTheme) -> String {
    format!(
        "Theme updated
  Result           design switched
  Previous theme   {previous}
  Active theme     {next}
  Applies to       new output in this session
  Usage            /theme to inspect current theme",
        previous = previous.as_str(),
        next = next.as_str()
    )
}

fn format_experimental_report(enabled: bool, mode: &str) -> String {
    let state = if enabled { "enabled" } else { "disabled" };
    let behavior = if enabled {
        "launches Clawie with --dangerously-skip-permissions and keeps the live session in danger-full-access"
    } else {
        "keeps standard approval behavior"
    };
    format!(
        "Experimental
  Uninterrupted    {state}
  Session mode     {mode}
  Behavior         {behavior}

Usage
  Inspect status with /experimental
  Enable with /experimental on
  Disable with /experimental off"
    )
}

fn format_experimental_switch_report(enabled: bool, path: &Path, mode: &str) -> String {
    let state = if enabled { "enabled" } else { "disabled" };
    format!(
        "Experimental updated
  Uninterrupted    {state}
  Session mode     {mode}
  Persisted file   {}
  Warning          experimental uninterrupted mode can modify files and run tools without further approval",
        path.display()
    )
}

fn normalize_experimental_mode(mode: Option<&str>) -> Result<Option<&str>, String> {
    match mode.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some("status" | "on" | "off") => Ok(mode),
        Some(other) => Err(format!(
            "unsupported experimental mode '{other}'. Use status, on, or off."
        )),
    }
}

fn print_experimental_report(mode: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let mode = normalize_experimental_mode(mode).map_err(std::io::Error::other)?;
    let enabled = match mode {
        Some("on") => {
            persist_experimental_uninterrupted(true)?;
            true
        }
        Some("off") => {
            persist_experimental_uninterrupted(false)?;
            false
        }
        _ => experimental_uninterrupted_enabled(),
    };
    println!(
        "{}",
        format_experimental_report(
            enabled,
            if enabled {
                "danger-full-access"
            } else {
                "workspace-write"
            }
        )
    );
    Ok(())
}

fn print_theme_report(name: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    match name {
        Some(name) => {
            let next = parse_terminal_theme_arg(name)?;
            let previous = active_terminal_theme();
            set_active_terminal_theme(next);
            if previous == next {
                println!("{}", format_theme_report(next));
            } else {
                println!("{}", format_theme_switch_report(previous, next));
            }
        }
        None => println!("{}", format_theme_report(active_terminal_theme())),
    }
    Ok(())
}

fn print_lean_report(mode: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let active = match mode.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => {
            let next = LeanMode::parse(value).ok_or_else(|| {
                format!("unsupported lean mode '{value}'. Use lite, full, ultra, or off.")
            })?;
            persist_lean_mode(next)?;
            next
        }
        None => active_lean_mode(),
    };
    println!("{}", format_lean_mode_report(active));
    Ok(())
}

fn format_cost_report(usage: TokenUsage) -> String {
    format!(
        "Cost
  Input tokens     {}
  Output tokens    {}
  Cache create     {}
  Cache read       {}
  Total tokens     {}",
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_creation_input_tokens,
        usage.cache_read_input_tokens,
        usage.total_tokens(),
    )
}

fn format_resume_report(session_path: &str, message_count: usize, turns: u32) -> String {
    format!(
        "Session resumed
  Session file     {session_path}
  Messages         {message_count}
  Turns            {turns}"
    )
}

fn render_resume_usage() -> String {
    format!(
        "Resume
  Usage            /resume <session-path|session-id|{LATEST_SESSION_REFERENCE}>
  Auto-save        ~/.claw/sessions/<session-id>.{PRIMARY_SESSION_EXTENSION}
  Tip              use /session list to inspect saved sessions"
    )
}

fn format_compact_report(removed: usize, resulting_messages: usize, skipped: bool) -> String {
    if skipped {
        format!(
            "Compact
  Result           skipped
  Reason           session below compaction threshold
  Messages kept    {resulting_messages}"
        )
    } else {
        format!(
            "Compact
  Result           compacted
  Messages removed {removed}
  Messages kept    {resulting_messages}"
        )
    }
}

fn format_auto_compaction_notice(removed: usize) -> String {
    format!(
        "Context compacted automatically · {removed} older messages summarized · continuing in this session"
    )
}

fn context_budget_for_model(model: &str) -> u32 {
    let model_window = builtin_model_definitions()
        .iter()
        .find(|definition| definition.model == resolve_model_alias(model))
        .map_or(128_000, |definition| definition.context_window);
    model_window.min(runtime::auto_compaction_threshold_from_env())
}

fn format_compact_suggestion(model: &str, used_input_tokens: u32) -> Option<String> {
    let budget = context_budget_for_model(model);
    let warning_at = budget.saturating_mul(80) / 100;
    (used_input_tokens >= warning_at).then(|| {
        format!(
            "Context is nearly full ({used_input_tokens}/{budget} tokens)\n  Run             /compact\n  Result          summarize older chat and continue in this same session"
        )
    })
}

fn parse_git_status_metadata(status: Option<&str>) -> (Option<PathBuf>, Option<String>) {
    parse_git_status_metadata_for(
        &env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        status,
    )
}

fn parse_git_status_branch(status: Option<&str>) -> Option<String> {
    let status = status?;
    let first_line = status.lines().next()?;
    let line = first_line.strip_prefix("## ")?;
    if line.starts_with("HEAD") {
        return Some("detached HEAD".to_string());
    }
    let branch = line.split(['.', ' ']).next().unwrap_or_default().trim();
    if branch.is_empty() {
        None
    } else {
        Some(branch.to_string())
    }
}

fn parse_git_workspace_summary(status: Option<&str>) -> GitWorkspaceSummary {
    let mut summary = GitWorkspaceSummary::default();
    let Some(status) = status else {
        return summary;
    };

    for line in status.lines() {
        if line.starts_with("## ") || line.trim().is_empty() {
            continue;
        }

        summary.changed_files += 1;
        let mut chars = line.chars();
        let index_status = chars.next().unwrap_or(' ');
        let worktree_status = chars.next().unwrap_or(' ');

        if index_status == '?' && worktree_status == '?' {
            summary.untracked_files += 1;
            continue;
        }

        if index_status != ' ' {
            summary.staged_files += 1;
        }
        if worktree_status != ' ' {
            summary.unstaged_files += 1;
        }
        if (matches!(index_status, 'U' | 'A') && matches!(worktree_status, 'U' | 'A'))
            || index_status == 'U'
            || worktree_status == 'U'
        {
            summary.conflicted_files += 1;
        }
    }

    summary
}

fn resolve_git_branch_for(cwd: &Path) -> Option<String> {
    let branch = run_git_capture_in(cwd, &["branch", "--show-current"])?;
    let branch = branch.trim();
    if !branch.is_empty() {
        return Some(branch.to_string());
    }

    let fallback = run_git_capture_in(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let fallback = fallback.trim();
    if fallback.is_empty() {
        None
    } else if fallback == "HEAD" {
        Some("detached HEAD".to_string())
    } else {
        Some(fallback.to_string())
    }
}

fn run_git_capture_in(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn find_git_root_in(cwd: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()?;
    if !output.status.success() {
        return Err("not a git repository".into());
    }
    let path = String::from_utf8(output.stdout)?.trim().to_string();
    if path.is_empty() {
        return Err("empty git root".into());
    }
    Ok(PathBuf::from(path))
}

fn parse_git_status_metadata_for(
    cwd: &Path,
    status: Option<&str>,
) -> (Option<PathBuf>, Option<String>) {
    let branch = resolve_git_branch_for(cwd).or_else(|| parse_git_status_branch(status));
    let project_root = find_git_root_in(cwd).ok();
    (project_root, branch)
}

#[allow(clippy::too_many_lines)]
fn run_resume_command(
    session_path: &Path,
    session: &Session,
    command: &SlashCommand,
) -> Result<ResumeCommandOutcome, Box<dyn std::error::Error>> {
    match command {
        SlashCommand::Help => Ok(ResumeCommandOutcome {
            session: session.clone(),
            message: Some(render_repl_help()),
        }),
        SlashCommand::Compact => {
            let result = runtime::compact_session(
                session,
                CompactionConfig {
                    max_estimated_tokens: 0,
                    ..CompactionConfig::default()
                },
            );
            let removed = result.removed_message_count;
            let kept = result.compacted_session.messages.len();
            let skipped = removed == 0;
            result.compacted_session.save_to_path(session_path)?;
            Ok(ResumeCommandOutcome {
                session: result.compacted_session,
                message: Some(format_compact_report(removed, kept, skipped)),
            })
        }
        SlashCommand::Clear { confirm } => {
            if !confirm {
                return Ok(ResumeCommandOutcome {
                    session: session.clone(),
                    message: Some(
                        "clear: confirmation required; rerun with /clear --confirm".to_string(),
                    ),
                });
            }
            let backup_path = write_session_clear_backup(session, session_path)?;
            let previous_session_id = session.session_id.clone();
            let cleared = Session::new();
            let new_session_id = cleared.session_id.clone();
            cleared.save_to_path(session_path)?;
            Ok(ResumeCommandOutcome {
                session: cleared,
                message: Some(format!(
                    "Session cleared\n  Mode             resumed session reset\n  Previous session {previous_session_id}\n  Backup           {}\n  Resume previous  claw --resume {}\n  New session      {new_session_id}\n  Session file     {}",
                    backup_path.display(),
                    backup_path.display(),
                    session_path.display()
                )),
            })
        }
        SlashCommand::Status => {
            let tracker = UsageTracker::from_session(session);
            let usage = tracker.cumulative_usage();
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(format_status_report(
                    "restored-session",
                    StatusUsage {
                        message_count: session.messages.len(),
                        turns: tracker.turns(),
                        latest: tracker.current_turn_usage(),
                        cumulative: usage,
                        estimated_tokens: 0,
                    },
                    default_permission_mode().as_str(),
                    &status_context(Some(session_path))?,
                )),
            })
        }
        SlashCommand::Sandbox => {
            let cwd = env::current_dir()?;
            let loader = ConfigLoader::default_for(&cwd);
            let runtime_config = loader.load()?;
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(format_sandbox_report(&resolve_sandbox_status(
                    runtime_config.sandbox(),
                    &cwd,
                ))),
            })
        }
        SlashCommand::Cost => {
            let usage = UsageTracker::from_session(session).cumulative_usage();
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(format_cost_report(usage)),
            })
        }
        SlashCommand::Providers { provider: None } => Ok(ResumeCommandOutcome {
            session: session.clone(),
            message: Some(format_providers_report()),
        }),
        SlashCommand::Providers { provider: Some(provider) } => Err(
            format!("provider credentials can only be changed in an active TUI session: /providers {provider}").into()
        ),
        SlashCommand::Experimental { mode } => {
            let mode = normalize_experimental_mode(mode.as_deref()).map_err(std::io::Error::other)?;
            let enabled = match mode {
                Some("on") => {
                    persist_experimental_uninterrupted(true)?;
                    true
                }
                Some("off") => {
                    persist_experimental_uninterrupted(false)?;
                    false
                }
                _ => experimental_uninterrupted_enabled(),
            };
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(format_experimental_report(
                    enabled,
                    if enabled { "danger-full-access" } else { "workspace-write" },
                )),
            })
        }
        SlashCommand::Config { section } => Ok(ResumeCommandOutcome {
            session: session.clone(),
            message: Some(render_config_report(section.as_deref())?),
        }),
        SlashCommand::Mcp { action, target } => {
            let cwd = env::current_dir()?;
            let args = match (action.as_deref(), target.as_deref()) {
                (None, None) => None,
                (Some(action), None) => Some(action.to_string()),
                (Some(action), Some(target)) => Some(format!("{action} {target}")),
                (None, Some(target)) => Some(target.to_string()),
            };
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(handle_mcp_slash_command(args.as_deref(), &cwd)?),
            })
        }
        SlashCommand::Chat => Ok(ResumeCommandOutcome {
            session: session.clone(),
            message: Some(
                "Chat mode is active.\n  File access       inspect folders, open files, and edit workspace files when needed\n  Current perms     resumed-session".to_string(),
            ),
        }),
        SlashCommand::Memory => Ok(ResumeCommandOutcome {
            session: session.clone(),
            message: Some(render_memory_report()?),
        }),
        SlashCommand::Init => Ok(ResumeCommandOutcome {
            session: session.clone(),
            message: Some(init_claude_md()?),
        }),
        SlashCommand::Diff => Ok(ResumeCommandOutcome {
            session: session.clone(),
            message: Some(render_diff_report_for(
                session_path.parent().unwrap_or_else(|| Path::new(".")),
            )?),
        }),
            SlashCommand::Map => Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(render_repo_map_report_for(
                    session_path.parent().unwrap_or_else(|| Path::new(".")),
                )?),
            }),
            SlashCommand::Lean { mode } => {
                let mode = match mode.as_deref() {
                    Some(value) => {
                        let next = LeanMode::parse(value).ok_or_else(|| {
                            format!(
                                "unsupported lean mode '{value}'. Use lite, full, ultra, or off."
                            )
                        })?;
                        persist_lean_mode(next)?;
                        next
                    }
                    None => active_lean_mode(),
                };
                Ok(ResumeCommandOutcome {
                    session: session.clone(),
                    message: Some(format_lean_mode_report(mode)),
                })
            }
            SlashCommand::LeanGain => Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(lean_gain_report().to_string()),
            }),
            SlashCommand::LeanHelp => Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(lean_help_report().to_string()),
            }),
            SlashCommand::Version => Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(render_version_report()),
            }),
        SlashCommand::Export { path } => {
            let export_path = resolve_export_path(path.as_deref(), session)?;
            fs::write(&export_path, render_export_text(session))?;
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(format!(
                    "Export\n  Result           wrote transcript\n  File             {}\n  Messages         {}",
                    export_path.display(),
                    session.messages.len(),
                )),
            })
        }
        SlashCommand::Agents { args } => {
            let cwd = env::current_dir()?;
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(handle_agents_slash_command(args.as_deref(), &cwd)?),
            })
        }
        SlashCommand::Skills { args } => {
            let cwd = env::current_dir()?;
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(handle_skills_slash_command(args.as_deref(), &cwd)?),
            })
        }
        SlashCommand::Theme { name } => {
            let message = match name {
                Some(name) => {
                    let next = parse_terminal_theme_arg(name)?;
                    let previous = active_terminal_theme();
                    set_active_terminal_theme(next);
                    if previous == next {
                        format_theme_report(next)
                    } else {
                        format_theme_switch_report(previous, next)
                    }
                }
                None => format_theme_report(active_terminal_theme()),
            };
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(message),
            })
        }
        SlashCommand::Artifacts => {
            let store = RustArtifactStore::new(&session.session_id)?;
            let artifacts = store.list_artifacts();
            let mut message = "Artifacts\n".to_string();
            if artifacts.is_empty() {
                message.push_str("  • no artifacts in this session\n");
                message.push_str("  • use /artifact-create <name> to create one\n");
            } else {
                message.push_str(&format!("  • total: {}\n", artifacts.len()));
                for art in artifacts {
                    let facing = if art.metadata.user_facing { "📄" } else { "🔧" };
                    message.push_str(&format!(
                        "  • {} `{}` — {} ({} bytes)\n",
                        facing,
                        art.name,
                        art.metadata.summary,
                        fs::read_to_string(&art.path).unwrap_or_default().len()
                    ));
                }
            }
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(message),
            })
        }
        SlashCommand::ArtifactCreate { name } => {
            let mut store = RustArtifactStore::new(&session.session_id)?;
            let message = match name {
                Some(art_name) => {
                    if store.get_by_name(&art_name).is_some() {
                        format!("  • artifact '{}' already exists — use a different name", art_name)
                    } else {
                        let content = format!("# {art_name}\n\nManual artifact creation.");
                        store.create(&art_name, &content, "Created via CLI")?;
                        format!("  • created artifact: {}", art_name)
                    }
                }
                None => "usage: /artifact-create <name>".to_string(),
            };
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(format!("Artifact Create\n{}", message)),
            })
        }
        SlashCommand::ArtifactView { name } => {
            let store = RustArtifactStore::new(&session.session_id)?;
            let message = match name {
                Some(art_name) => {
                    if let Some(art) = store.get_by_name(&art_name) {
                        let content = fs::read_to_string(&art.path).unwrap_or_default();
                        format!(
                            "Artifact View\n  • name: {}\n  • summary: {}\n  • user_facing: {}\n\n{}",
                            art.name,
                            art.metadata.summary,
                            art.metadata.user_facing,
                            content
                        )
                    } else {
                        format!("Artifact View\n  • artifact '{}' not found", art_name)
                    }
                }
                None => "usage: /artifact-view <name>".to_string(),
            };
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(message),
            })
        }
        SlashCommand::Unknown(name) => Err(format_unknown_slash_command(name).into()),
        SlashCommand::WebUi
        | SlashCommand::Bughunter { .. }
        | SlashCommand::Commit { .. }
        | SlashCommand::Undo
        | SlashCommand::Pr { .. }
        | SlashCommand::Issue { .. }
        | SlashCommand::Ultraplan { .. }
        | SlashCommand::Teleport { .. }
        | SlashCommand::DebugToolCall { .. }
        | SlashCommand::Steer { .. }
        | SlashCommand::FollowUp { .. }
        | SlashCommand::Btw { .. }
        | SlashCommand::Team { .. }
        | SlashCommand::LeanReview
        | SlashCommand::LeanAudit
        | SlashCommand::LeanDebt
        | SlashCommand::Resume { .. }
        | SlashCommand::Model { .. }
        | SlashCommand::Permissions { .. }
        | SlashCommand::Session { .. }
        | SlashCommand::Plugins { .. }
        | SlashCommand::Doctor
        | SlashCommand::Login
        | SlashCommand::Logout
        | SlashCommand::Vim
        | SlashCommand::Upgrade
        | SlashCommand::Stats
        | SlashCommand::Share
        | SlashCommand::Feedback
        | SlashCommand::Files
        | SlashCommand::Fast
        | SlashCommand::Exit
        | SlashCommand::Summary
        | SlashCommand::Desktop { .. }
        | SlashCommand::Agentic { .. }
        | SlashCommand::Brief
        | SlashCommand::Advisor
        | SlashCommand::Stickers
        | SlashCommand::Insights
        | SlashCommand::Thinkback
        | SlashCommand::ReleaseNotes
        | SlashCommand::SecurityReview
        | SlashCommand::Keybindings
        | SlashCommand::PrivacySettings
        | SlashCommand::Plan { .. }
        | SlashCommand::Review { .. }
        | SlashCommand::Tasks { .. }
        | SlashCommand::Voice { .. }
        | SlashCommand::Usage { .. }
        | SlashCommand::Rename { .. }
        | SlashCommand::Copy { .. }
        | SlashCommand::Hooks { .. }
        | SlashCommand::Context { .. }
        | SlashCommand::Color { .. }
        | SlashCommand::Effort { .. }
        | SlashCommand::Branch { .. }
        | SlashCommand::Rewind { .. }
        | SlashCommand::Ide { .. }
        | SlashCommand::Tag { .. }
        | SlashCommand::OutputStyle { .. }
        | SlashCommand::AddDir { .. } => Err("unsupported resumed slash command".into()),
    }
}

fn clip_terminal_text(value: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    if width == 0 { return String::new(); }
    let clean: String = value.chars().filter(|ch| !ch.is_control()).collect();
    if unicode_width::UnicodeWidthStr::width(clean.as_str()) <= width { return clean; }
    let mut output = String::new();
    let mut used = 0;
    for ch in clean.chars() {
        let cells = ch.width().unwrap_or(0);
        if used + cells > width.saturating_sub(1) { break; }
        output.push(ch); used += cells;
    }
    output.push('…');
    output
}

fn session_tab_title(session: &Session, preview: Option<&str>) -> Option<String> {
    let text = session.messages.iter()
        .filter(|message| message.role == MessageRole::User)
        .flat_map(|message| &message.blocks)
        .filter_map(|block| match block { ContentBlock::Text { text } => Some(text.as_str()), _ => None })
        .find(|text| !text.trim().is_empty())
        .or_else(|| preview.filter(|text| !text.trim().is_empty()))?;
    let title = text.split_whitespace().take(8).collect::<Vec<_>>().join(" ");
    Some(title.chars().filter(|ch| !ch.is_control()).take(120).collect())
}

fn workspace_approval_matches(workspace: &Path, approved: Option<&Path>) -> bool {
    approved.and_then(|path| path.canonicalize().ok())
        .zip(workspace.canonicalize().ok())
        .is_some_and(|(approved, workspace)| approved == workspace)
}

fn run_repl(
    model: String,
    allowed_tools: Option<AllowedToolSet>,
    permission_mode: PermissionMode,
) -> Result<(), Box<dyn std::error::Error>> {
    if io::stdin().is_terminal() && io::stdout().is_terminal()
        && env::var_os("CLAWIE_TUI_CHILD").is_none()
        && env::var_os("CLAWIE_NO_TUI").is_none()
    {
        return tui::run();
    }
    let workspace = env::current_dir()?.canonicalize()?;
    let approved_folder = env::var_os("CLAWIE_TUI_APPROVED_FOLDER").map(PathBuf::from);
    env::remove_var("CLAWIE_TUI_APPROVED_FOLDER");
    let inherited_approval = env::var("CLAWIE_TUI_CHILD").as_deref() == Ok("1")
        && workspace_approval_matches(&workspace, approved_folder.as_deref());
    if !inherited_approval && !confirm_workspace_access()? {
        println!("Clawie closed. Folder access was not approved.");
        return Ok(());
    }
    // Report approval as soon as it happens, including during slow startup.
    if let Some(path) = env::var_os("CLAWIE_TUI_STATUS") {
        let path = PathBuf::from(path);
        let temporary = path.with_extension("tmp");
        let value = json!({"folder": workspace.display().to_string(), "workspace_approved": true});
        if fs::write(&temporary, value.to_string()).is_ok() { let _ = fs::rename(temporary, path); }
    }

    let mut cli = LiveCli::new(model, true, allowed_tools, permission_mode)?;
    let mut editor = input::LineEditor::new(
        input::prompt_prefix(),
        cli.repl_completion_candidates().unwrap_or_default(),
    );
    editor.set_model(&cli.model);
    if io::stdout().is_terminal() {
        let load_frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];
        for frame in load_frames {
            print!("\r\x1b[2K  \x1b[38;5;208m{frame}\x1b[0m \x1b[2mLoading Clawie workspace…\x1b[0m");
            let _ = io::stdout().flush();
            thread::sleep(Duration::from_millis(45));
        }
        print!("\r\x1b[2K");
        let _ = io::stdout().flush();

        // Reveal logo + metadata, then animate the little red phantom-square line.
        let (body, help) = cli.startup_banner_parts();
        for line in body.lines() {
            println!("{line}");
            let _ = io::stdout().flush();
            // Slightly snappier reveal — still feels intentional, less laggy.
            thread::sleep(Duration::from_millis(12));
        }
        let mut stdout = io::stdout();
        let _ = animate_phantom_square_separator(
            &mut stdout,
            12,
            18,
            Duration::from_millis(28),
        );
        // Keep the shortcut hint out of the persistent transcript. The
        // composer remains self-explanatory through slash completion and the
        // transient startup banner should not reappear after a submission.
        let _ = help;
        let _ = io::stdout().flush();
    } else {
        println!("{}", cli.startup_banner());
    }

    loop {
        if cli.sync_model_from_shared_settings()? {
            editor.set_model(&cli.model);
        }
        editor.set_completions(cli.repl_completion_candidates().unwrap_or_default());
        cli.write_tui_status(true, None);
        let outcome = editor.read_line()?;
        cli.write_tui_status(false, None);
        match outcome {
            input::ReadOutcome::Submit(input) => {
                if cli.sync_model_from_shared_settings()? {
                    editor.set_model(&cli.model);
                }
                let trimmed = input.trim().to_string();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed == "/" {
                    println!("{}", render_repl_help());
                    continue;
                }
                if matches!(trimmed.as_str(), "/exit" | "/quit") {
                    cli.persist_session()?;
                    break;
                }
                match SlashCommand::parse(&trimmed) {
                    Ok(Some(command)) => {
                        if cli.handle_repl_command(command)? {
                            cli.persist_session()?;
                        }
                        editor.set_model(&cli.model);
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        eprintln!("{error}");
                        continue;
                    }
                }
                cli.write_tui_status(false, Some(&trimmed));
                editor.push_history(input);
                cli.run_turn(&trimmed, false)?;
                cli.drain_queued_turns()?;
            }
            input::ReadOutcome::FollowUp(input) => {
                if cli.sync_model_from_shared_settings()? {
                    editor.set_model(&cli.model);
                }
                let trimmed = input.trim().to_string();
                if trimmed.is_empty() {
                    continue;
                }
                cli.write_tui_status(false, Some(&trimmed));
                editor.push_history(input);
                cli.enqueue_follow_up(trimmed);
                cli.drain_queued_turns()?;
            }
            input::ReadOutcome::Cancel => {}
            input::ReadOutcome::Exit => {
                cli.persist_session()?;
                break;
            }
        }
    }

    Ok(())
}

fn confirm_workspace_access() -> io::Result<bool> {
    let workspace = env::current_dir()?
        .canonicalize()
        .unwrap_or_else(|_| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    if !io::stdin().is_terminal() {
        eprintln!(
            "Clawie needs an interactive terminal to approve Mac access.\n  Starting folder  {}",
            workspace.display()
        );
        return Ok(false);
    }

    let mut stdout = io::stdout();
    let theme = active_terminal_theme();
    writeln!(stdout, "{}", format_workspace_access_card(&workspace, theme))?;
    let accent = workspace_access_accent(theme);
    write!(
        stdout,
        "  {accent}◆\x1b[0m  Allow Clawie to continue?  \x1b[1m[y] YES\x1b[0m    \x1b[2m[N] CLOSE\x1b[0m  {accent}›\x1b[0m "
    )?;
    stdout.flush()?;

    let mut response = String::new();
    if io::stdin().read_line(&mut response)? == 0 {
        return Ok(false);
    }

    let approved = workspace_access_response_allows(&response);
    if approved {
        clear_workspace_access_screen(&mut stdout)?;
    }
    Ok(approved)
}

fn workspace_access_response_allows(response: &str) -> bool {
    matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn clear_workspace_access_screen(stdout: &mut impl Write) -> io::Result<()> {
    write!(stdout, "\x1b[2J\x1b[H")?;
    stdout.flush()
}

fn workspace_access_accent(theme: TerminalTheme) -> &'static str {
    match theme {
        TerminalTheme::Chrome => "\x1b[38;5;250m",
        TerminalTheme::ClawieRed => "\x1b[38;5;203m",
        TerminalTheme::Ocean => "\x1b[38;5;75m",
        TerminalTheme::Mint => "\x1b[38;5;114m",
        TerminalTheme::Lavender => "\x1b[38;5;141m",
        _ => "\x1b[38;5;208m",
    }
}

fn format_workspace_access_card(workspace: &Path, theme: TerminalTheme) -> String {
    let color = workspace_access_accent(theme);
    let rail = format!("{color}┃\x1b[0m");
    let accent = format!("{color}░▒░░▒░░▒\x1b[0m");
    format!(
        "\n  {accent}  \x1b[1mCLAWIE · MAC ACCESS\x1b[0m  {accent}\n\n  {rail}  \x1b[1mSTARTING FOLDER\x1b[0m\n  {rail}  {}\n  {rail}\n  {rail}  \x1b[1mACCESS\x1b[0m  work with files and tools across this Mac\n  {rail}  \x1b[1mSESSION\x1b[0m  approval applies until Clawie closes\n  {rail}  \x1b[1mSYSTEM\x1b[0m  macOS privacy protections still apply\n  {rail}\n  {color}  ╰─\x1b[0m  Nothing starts until you approve.\n",
        workspace.display(),
    )
}

#[derive(Debug, Clone)]
struct SessionHandle {
    id: String,
    path: PathBuf,
}

#[derive(Debug, Clone)]
struct ManagedSessionSummary {
    id: String,
    title: Option<String>,
    path: PathBuf,
    modified_epoch_millis: u128,
    message_count: usize,
    parent_session_id: Option<String>,
    branch_name: Option<String>,
}

struct LiveCli {
    model: String,
    allowed_tools: Option<AllowedToolSet>,
    permission_mode: PermissionMode,
    system_prompt: Vec<String>,
    runtime: BuiltRuntime,
    session: SessionHandle,
    steer_queue: VecDeque<String>,
    btw_queue: VecDeque<String>,
    follow_up_queue: VecDeque<String>,
}

struct RuntimePluginState {
    feature_config: runtime::RuntimeFeatureConfig,
    tool_registry: GlobalToolRegistry,
    plugin_registry: PluginRegistry,
    mcp_state: Option<Arc<Mutex<RuntimeMcpState>>>,
}

struct RuntimeMcpState {
    runtime: tokio::runtime::Runtime,
    manager: McpServerManager,
    pending_servers: Vec<String>,
    degraded_report: Option<runtime::McpDegradedReport>,
}

struct BuiltRuntime {
    runtime: Option<ConversationRuntime<RuntimeApiClient, CliToolExecutor>>,
    plugin_registry: PluginRegistry,
    plugins_active: bool,
    mcp_state: Option<Arc<Mutex<RuntimeMcpState>>>,
    mcp_active: bool,
}

impl BuiltRuntime {
    fn new(
        runtime: ConversationRuntime<RuntimeApiClient, CliToolExecutor>,
        plugin_registry: PluginRegistry,
        mcp_state: Option<Arc<Mutex<RuntimeMcpState>>>,
    ) -> Self {
        Self {
            runtime: Some(runtime),
            plugin_registry,
            plugins_active: true,
            mcp_state,
            mcp_active: true,
        }
    }

    fn with_hook_abort_signal(mut self, hook_abort_signal: runtime::HookAbortSignal) -> Self {
        let runtime = self
            .runtime
            .take()
            .expect("runtime should exist before installing hook abort signal");
        self.runtime = Some(runtime.with_hook_abort_signal(hook_abort_signal));
        self
    }

    fn shutdown_plugins(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.plugins_active {
            self.plugin_registry.shutdown()?;
            self.plugins_active = false;
        }
        Ok(())
    }

    fn shutdown_mcp(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.mcp_active {
            if let Some(mcp_state) = &self.mcp_state {
                mcp_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .shutdown()?;
            }
            self.mcp_active = false;
        }
        Ok(())
    }
}

impl Deref for BuiltRuntime {
    type Target = ConversationRuntime<RuntimeApiClient, CliToolExecutor>;

    fn deref(&self) -> &Self::Target {
        self.runtime
            .as_ref()
            .expect("runtime should exist while built runtime is alive")
    }
}

impl DerefMut for BuiltRuntime {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.runtime
            .as_mut()
            .expect("runtime should exist while built runtime is alive")
    }
}

impl Drop for BuiltRuntime {
    fn drop(&mut self) {
        let _ = self.shutdown_mcp();
        let _ = self.shutdown_plugins();
    }
}

#[derive(Debug, Deserialize)]
struct ToolSearchRequest {
    query: String,
    max_results: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct McpToolRequest {
    #[serde(rename = "qualifiedName")]
    qualified_name: Option<String>,
    tool: Option<String>,
    arguments: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct ListMcpResourcesRequest {
    server: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ReadMcpResourceRequest {
    server: String,
    uri: String,
}

impl RuntimeMcpState {
    fn new(
        runtime_config: &runtime::RuntimeConfig,
    ) -> Result<Option<(Self, runtime::McpToolDiscoveryReport)>, Box<dyn std::error::Error>> {
        let mut manager = McpServerManager::from_runtime_config(runtime_config);
        if manager.server_names().is_empty() && manager.unsupported_servers().is_empty() {
            return Ok(None);
        }

        let runtime = tokio::runtime::Runtime::new()?;
        let discovery = runtime.block_on(manager.discover_tools_best_effort());
        let pending_servers = discovery
            .failed_servers
            .iter()
            .map(|failure| failure.server_name.clone())
            .chain(
                discovery
                    .unsupported_servers
                    .iter()
                    .map(|server| server.server_name.clone()),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let available_tools = discovery
            .tools
            .iter()
            .map(|tool| tool.qualified_name.clone())
            .collect::<Vec<_>>();
        let failed_server_names = pending_servers.iter().cloned().collect::<BTreeSet<_>>();
        let working_servers = manager
            .server_names()
            .into_iter()
            .filter(|server_name| !failed_server_names.contains(server_name))
            .collect::<Vec<_>>();
        let failed_servers =
            discovery
                .failed_servers
                .iter()
                .map(|failure| runtime::McpFailedServer {
                    server_name: failure.server_name.clone(),
                    phase: runtime::McpLifecyclePhase::ToolDiscovery,
                    error: runtime::McpErrorSurface::new(
                        runtime::McpLifecyclePhase::ToolDiscovery,
                        Some(failure.server_name.clone()),
                        failure.error.clone(),
                        std::collections::BTreeMap::new(),
                        true,
                    ),
                })
                .chain(discovery.unsupported_servers.iter().map(|server| {
                    runtime::McpFailedServer {
                        server_name: server.server_name.clone(),
                        phase: runtime::McpLifecyclePhase::ServerRegistration,
                        error: runtime::McpErrorSurface::new(
                            runtime::McpLifecyclePhase::ServerRegistration,
                            Some(server.server_name.clone()),
                            server.reason.clone(),
                            std::collections::BTreeMap::from([(
                                "transport".to_string(),
                                format!("{:?}", server.transport).to_ascii_lowercase(),
                            )]),
                            false,
                        ),
                    }
                }))
                .collect::<Vec<_>>();
        let degraded_report = (!failed_servers.is_empty()).then(|| {
            runtime::McpDegradedReport::new(
                working_servers,
                failed_servers,
                available_tools.clone(),
                available_tools,
            )
        });

        Ok(Some((
            Self {
                runtime,
                manager,
                pending_servers,
                degraded_report,
            },
            discovery,
        )))
    }

    fn shutdown(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.runtime.block_on(self.manager.shutdown())?;
        Ok(())
    }

    fn pending_servers(&self) -> Option<Vec<String>> {
        (!self.pending_servers.is_empty()).then(|| self.pending_servers.clone())
    }

    fn degraded_report(&self) -> Option<runtime::McpDegradedReport> {
        self.degraded_report.clone()
    }

    fn server_names(&self) -> Vec<String> {
        self.manager.server_names()
    }

    fn call_tool(
        &mut self,
        qualified_tool_name: &str,
        arguments: Option<serde_json::Value>,
    ) -> Result<String, ToolError> {
        let response = self
            .runtime
            .block_on(self.manager.call_tool(qualified_tool_name, arguments))
            .map_err(|error| ToolError::new(error.to_string()))?;
        if let Some(error) = response.error {
            return Err(ToolError::new(format!(
                "MCP tool `{qualified_tool_name}` returned JSON-RPC error: {} ({})",
                error.message, error.code
            )));
        }

        let result = response.result.ok_or_else(|| {
            ToolError::new(format!(
                "MCP tool `{qualified_tool_name}` returned no result payload"
            ))
        })?;
        serde_json::to_string_pretty(&result).map_err(|error| ToolError::new(error.to_string()))
    }

    fn list_resources_for_server(&mut self, server_name: &str) -> Result<String, ToolError> {
        let result = self
            .runtime
            .block_on(self.manager.list_resources(server_name))
            .map_err(|error| ToolError::new(error.to_string()))?;
        serde_json::to_string_pretty(&json!({
            "server": server_name,
            "resources": result.resources,
        }))
        .map_err(|error| ToolError::new(error.to_string()))
    }

    fn list_resources_for_all_servers(&mut self) -> Result<String, ToolError> {
        let mut resources = Vec::new();
        let mut failures = Vec::new();

        for server_name in self.server_names() {
            match self
                .runtime
                .block_on(self.manager.list_resources(&server_name))
            {
                Ok(result) => resources.push(json!({
                    "server": server_name,
                    "resources": result.resources,
                })),
                Err(error) => failures.push(json!({
                    "server": server_name,
                    "error": error.to_string(),
                })),
            }
        }

        if resources.is_empty() && !failures.is_empty() {
            let message = failures
                .iter()
                .filter_map(|failure| failure.get("error").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ToolError::new(message));
        }

        serde_json::to_string_pretty(&json!({
            "resources": resources,
            "failures": failures,
        }))
        .map_err(|error| ToolError::new(error.to_string()))
    }

    fn read_resource(&mut self, server_name: &str, uri: &str) -> Result<String, ToolError> {
        let result = self
            .runtime
            .block_on(self.manager.read_resource(server_name, uri))
            .map_err(|error| ToolError::new(error.to_string()))?;
        serde_json::to_string_pretty(&json!({
            "server": server_name,
            "contents": result.contents,
        }))
        .map_err(|error| ToolError::new(error.to_string()))
    }
}

fn build_runtime_mcp_state(
    runtime_config: &runtime::RuntimeConfig,
) -> Result<
    (
        Option<Arc<Mutex<RuntimeMcpState>>>,
        Vec<RuntimeToolDefinition>,
    ),
    Box<dyn std::error::Error>,
> {
    let Some((mcp_state, discovery)) = RuntimeMcpState::new(runtime_config)? else {
        return Ok((None, Vec::new()));
    };

    let mut runtime_tools = discovery
        .tools
        .iter()
        .map(mcp_runtime_tool_definition)
        .collect::<Vec<_>>();
    if !mcp_state.server_names().is_empty() {
        runtime_tools.extend(mcp_wrapper_tool_definitions());
    }

    Ok((Some(Arc::new(Mutex::new(mcp_state))), runtime_tools))
}

fn mcp_runtime_tool_definition(tool: &runtime::ManagedMcpTool) -> RuntimeToolDefinition {
    RuntimeToolDefinition {
        name: tool.qualified_name.clone(),
        description: Some(
            tool.tool
                .description
                .clone()
                .unwrap_or_else(|| format!("Invoke MCP tool `{}`.", tool.qualified_name)),
        ),
        input_schema: tool.tool.input_schema.clone().unwrap_or_else(|| {
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": true
            })
        }),
        required_permission: permission_mode_for_mcp_tool(&tool.tool),
    }
}

fn mcp_wrapper_tool_definitions() -> Vec<RuntimeToolDefinition> {
    vec![
        RuntimeToolDefinition {
            name: "MCPTool".to_string(),
            description: Some(
                "Call a configured MCP tool by its qualified name and JSON arguments.".to_string(),
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "qualifiedName": { "type": "string" },
                    "arguments": {}
                },
                "required": ["qualifiedName"],
                "additionalProperties": false
            }),
            required_permission: PermissionMode::DangerFullAccess,
        },
        RuntimeToolDefinition {
            name: "ListMcpResourcesTool".to_string(),
            description: Some(
                "List MCP resources from one configured server or from every connected server."
                    .to_string(),
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string" }
                },
                "additionalProperties": false
            }),
            required_permission: PermissionMode::ReadOnly,
        },
        RuntimeToolDefinition {
            name: "ReadMcpResourceTool".to_string(),
            description: Some("Read a specific MCP resource from a configured server.".to_string()),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string" },
                    "uri": { "type": "string" }
                },
                "required": ["server", "uri"],
                "additionalProperties": false
            }),
            required_permission: PermissionMode::ReadOnly,
        },
    ]
}

fn permission_mode_for_mcp_tool(tool: &McpTool) -> PermissionMode {
    let read_only = mcp_annotation_flag(tool, "readOnlyHint");
    let destructive = mcp_annotation_flag(tool, "destructiveHint");
    let open_world = mcp_annotation_flag(tool, "openWorldHint");

    if read_only && !destructive && !open_world {
        PermissionMode::ReadOnly
    } else if destructive || open_world {
        PermissionMode::DangerFullAccess
    } else {
        PermissionMode::WorkspaceWrite
    }
}

fn mcp_annotation_flag(tool: &McpTool, key: &str) -> bool {
    tool.annotations
        .as_ref()
        .and_then(|annotations| annotations.get(key))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

struct HookAbortMonitor {
    stop_tx: Option<Sender<()>>,
    join_handle: Option<JoinHandle<()>>,
}

impl HookAbortMonitor {
    fn spawn(abort_signal: runtime::HookAbortSignal) -> Self {
        Self::spawn_with_waiter(abort_signal, move |stop_rx, abort_signal| {
            if io::stdin().is_terminal() && io::stdout().is_terminal() {
                use crossterm::event::{poll, read, Event, KeyCode, KeyEventKind, KeyModifiers};
                use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

                if enable_raw_mode().is_ok() {
                    loop {
                        if stop_rx.try_recv().is_ok() {
                            let _ = disable_raw_mode();
                            return;
                        }
                        match poll(Duration::from_millis(100)) {
                            Ok(true) => match read() {
                                Ok(Event::Key(key))
                                    if key.kind == KeyEventKind::Press
                                        && (matches!(key.code, KeyCode::Esc)
                                            || (matches!(key.code, KeyCode::Char('c'))
                                                && key
                                                    .modifiers
                                                    .contains(KeyModifiers::CONTROL))) =>
                                {
                                    abort_signal.abort();
                                    let _ = disable_raw_mode();
                                    return;
                                }
                                Ok(_) => {}
                                Err(_) => {
                                    let _ = disable_raw_mode();
                                    return;
                                }
                            },
                            Ok(false) => {}
                            Err(_) => {
                                let _ = disable_raw_mode();
                                return;
                            }
                        }
                    }
                }
            }

            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };

            runtime.block_on(async move {
                let wait_for_stop = tokio::task::spawn_blocking(move || {
                    let _ = stop_rx.recv();
                });

                tokio::select! {
                    result = tokio::signal::ctrl_c() => {
                        if result.is_ok() {
                            abort_signal.abort();
                        }
                    }
                    _ = wait_for_stop => {}
                }
            });
        })
    }

    fn spawn_with_waiter<F>(abort_signal: runtime::HookAbortSignal, wait_for_interrupt: F) -> Self
    where
        F: FnOnce(Receiver<()>, runtime::HookAbortSignal) + Send + 'static,
    {
        let (stop_tx, stop_rx) = mpsc::channel();
        let join_handle = thread::spawn(move || wait_for_interrupt(stop_rx, abort_signal));

        Self {
            stop_tx: Some(stop_tx),
            join_handle: Some(join_handle),
        }
    }

    fn stop(mut self) {
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(());
        }
        if let Some(join_handle) = self.join_handle.take() {
            let _ = join_handle.join();
        }
    }
}

const FILE_MENTION_MAX_VISITED: usize = 20_000;
const FILE_MENTION_MAX_MATCHES: usize = 5;
const FILE_MENTION_PREVIEW_LINES: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileMentionMatch {
    path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileMentionResolution {
    mention: String,
    matches: Vec<FileMentionMatch>,
}

fn expand_file_mentions_for_prompt(input: &str) -> String {
    let mentions = extract_file_mentions(input);
    if mentions.is_empty() {
        return input.to_string();
    }

    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let home = env::var_os("HOME").map(PathBuf::from);
    expand_file_mentions_with_roots(input, &cwd, home.as_deref())
}

fn expand_file_mentions_with_roots(input: &str, cwd: &Path, home: Option<&Path>) -> String {
    let mentions = extract_file_mentions(input);
    if mentions.is_empty() {
        return input.to_string();
    }

    let roots = file_mention_search_roots(cwd, home);
    let resolutions = mentions
        .iter()
        .map(|mention| resolve_file_mention(mention, cwd, &roots))
        .collect::<Vec<_>>();
    let mention_context = render_file_mention_context(&resolutions);
    if mention_context.is_empty() {
        input.to_string()
    } else {
        format!("{input}\n\n{mention_context}")
    }
}

fn extract_file_mentions(input: &str) -> Vec<String> {
    let mut mentions = Vec::new();
    let mut seen = HashSet::new();
    let chars = input.char_indices().collect::<Vec<_>>();
    let mut index = 0;

    while index < chars.len() {
        let (byte_index, ch) = chars[index];
        if ch != '@' {
            index += 1;
            continue;
        }
        if byte_index > 0
            && input[..byte_index]
                .chars()
                .next_back()
                .is_some_and(|prev| !prev.is_whitespace())
        {
            index += 1;
            continue;
        }

        let mut cursor = index + 1;
        while cursor < chars.len() && chars[cursor].1.is_whitespace() {
            cursor += 1;
        }
        if cursor >= chars.len() {
            break;
        }

        let mention = if matches!(chars[cursor].1, '"' | '\'') {
            let quote = chars[cursor].1;
            cursor += 1;
            let start = cursor;
            while cursor < chars.len() && chars[cursor].1 != quote {
                cursor += 1;
            }
            let end_byte = chars
                .get(cursor)
                .map_or(input.len(), |(end_byte, _)| *end_byte);
            let start_byte = chars
                .get(start)
                .map_or(input.len(), |(start_byte, _)| *start_byte);
            index = cursor.saturating_add(1);
            input[start_byte..end_byte].trim().to_string()
        } else {
            let start = cursor;
            while cursor < chars.len() && !chars[cursor].1.is_whitespace() {
                cursor += 1;
            }
            let start_byte = chars
                .get(start)
                .map_or(input.len(), |(start_byte, _)| *start_byte);
            let end_byte = chars
                .get(cursor)
                .map_or(input.len(), |(end_byte, _)| *end_byte);
            index = cursor;
            trim_mention_token(&input[start_byte..end_byte])
        };

        if !mention.is_empty() && seen.insert(mention.clone()) {
            mentions.push(mention);
        }
    }

    mentions
}

fn trim_mention_token(token: &str) -> String {
    token
        .trim()
        .trim_end_matches(|ch: char| matches!(ch, ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}'))
        .to_string()
}

fn file_mention_search_roots(cwd: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    push_unique_existing_root(&mut roots, cwd);
    if let Some(home) = home {
        for child in ["Documents", "Desktop", "Downloads"] {
            push_unique_existing_root(&mut roots, &home.join(child));
        }
    }
    roots
}

fn push_unique_existing_root(roots: &mut Vec<PathBuf>, root: &Path) {
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if canonical.exists() && !roots.iter().any(|existing| existing == &canonical) {
        roots.push(canonical);
    }
}

fn resolve_file_mention(mention: &str, cwd: &Path, roots: &[PathBuf]) -> FileMentionResolution {
    let mut matches = Vec::new();
    let exact_path = Path::new(mention);
    let exact_candidate = if exact_path.is_absolute() {
        exact_path.to_path_buf()
    } else {
        cwd.join(exact_path)
    };
    if exact_candidate.is_file() {
        matches.push(FileMentionMatch {
            path: fs::canonicalize(&exact_candidate).unwrap_or(exact_candidate),
        });
    } else {
        matches.extend(search_file_mention_matches(mention, roots));
    }

    FileMentionResolution {
        mention: mention.to_string(),
        matches,
    }
}

fn search_file_mention_matches(mention: &str, roots: &[PathBuf]) -> Vec<FileMentionMatch> {
    let query = normalize_mention_query(mention);
    if query.is_empty() {
        return Vec::new();
    }

    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    let mut visited = 0usize;

    for root in roots {
        let mut stack = vec![root.clone()];
        while let Some(path) = stack.pop() {
            if visited >= FILE_MENTION_MAX_VISITED {
                break;
            }
            visited += 1;

            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_dir() {
                if should_skip_file_mention_dir(&path) {
                    continue;
                }
                let Ok(entries) = fs::read_dir(&path) else {
                    continue;
                };
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
                continue;
            }
            if !metadata.is_file() {
                continue;
            }

            let score = score_file_mention_match(&path, &query, mention);
            if score == usize::MAX {
                continue;
            }
            let canonical = fs::canonicalize(&path).unwrap_or(path);
            if seen.insert(canonical.clone()) {
                candidates.push((score, canonical));
            }
        }
    }

    candidates.sort_by(|(left_score, left_path), (right_score, right_path)| {
        left_score.cmp(right_score).then_with(|| {
            left_path
                .to_string_lossy()
                .cmp(&right_path.to_string_lossy())
        })
    });
    candidates
        .into_iter()
        .take(FILE_MENTION_MAX_MATCHES)
        .map(|(_, path)| FileMentionMatch { path })
        .collect()
}

fn normalize_mention_query(value: &str) -> String {
    value.trim().trim_start_matches("./").to_ascii_lowercase()
}

fn should_skip_file_mention_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    matches!(
        name,
        ".git"
            | ".hg"
            | ".svn"
            | "target"
            | "node_modules"
            | ".next"
            | "dist"
            | "build"
            | ".clawd-agents"
            | ".claw"
            | ".codex"
    )
}

fn score_file_mention_match(path: &Path, query: &str, original: &str) -> usize {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let file_stem = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let path_text = path.to_string_lossy().to_ascii_lowercase();
    let query_has_separator = original.contains('/') || original.contains('\\');

    if file_name == query {
        0
    } else if file_stem == query {
        1
    } else if query_has_separator && path_text.ends_with(query) {
        2
    } else if file_name.contains(query) {
        3 + file_name.len().saturating_sub(query.len())
    } else if path_text.contains(query) {
        10_000 + path_text.len().saturating_sub(query.len())
    } else {
        usize::MAX
    }
}

fn render_file_mention_context(resolutions: &[FileMentionResolution]) -> String {
    let mut sections = Vec::new();
    for resolution in resolutions {
        if resolution.matches.is_empty() {
            sections.push(format!(
                "- @{}: no matching local file was found in the workspace, Documents, Desktop, or Downloads.",
                resolution.mention
            ));
            continue;
        }

        let primary = &resolution.matches[0].path;
        let mut section = format!(
            "- @{} resolved to `{}`",
            resolution.mention,
            primary.display()
        );
        match read_file(
            primary.to_string_lossy().as_ref(),
            Some(0),
            Some(FILE_MENTION_PREVIEW_LINES),
        ) {
            Ok(output) => {
                section.push_str(&format!(
                    "\n\n```text\n{}\n```",
                    output.file.content.trim_end()
                ));
                if output.file.total_lines > output.file.num_lines {
                    section.push_str(&format!(
                        "\n\n[Showing lines {}-{} of {}.]",
                        output.file.start_line,
                        output
                            .file
                            .start_line
                            .saturating_add(output.file.num_lines.saturating_sub(1)),
                        output.file.total_lines
                    ));
                }
            }
            Err(error) => {
                section.push_str(&format!("\n\n[Could not read file preview: {error}.]"));
            }
        }
        if resolution.matches.len() > 1 {
            let alternatives = resolution.matches[1..]
                .iter()
                .map(|candidate| format!("`{}`", candidate.path.display()))
                .collect::<Vec<_>>()
                .join(", ");
            section.push_str(&format!("\n\nOther matches: {alternatives}"));
        }
        sections.push(section);
    }

    if sections.is_empty() {
        String::new()
    } else {
        format!(
            "<local_file_mentions>\nThe user referenced local files with @mentions. Use this context as user-provided file context.\n\n{}\n</local_file_mentions>",
            sections.join("\n\n")
        )
    }
}

impl LiveCli {
    fn new(
        model: String,
        enable_tools: bool,
        allowed_tools: Option<AllowedToolSet>,
        permission_mode: PermissionMode,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let system_prompt = build_system_prompt()?;
        let session_state = Session::new();
        let session = create_managed_session_handle(&session_state.session_id)?;
        let runtime = build_runtime(
            session_state.with_persistence_path(session.path.clone()),
            &session.id,
            model.clone(),
            system_prompt.clone(),
            enable_tools,
            true,
            allowed_tools.clone(),
            permission_mode,
            None,
        )?;
        let cli = Self {
            model,
            allowed_tools,
            permission_mode,
            system_prompt,
            runtime,
            session,
            steer_queue: VecDeque::new(),
            btw_queue: VecDeque::new(),
            follow_up_queue: VecDeque::new(),
        };
        cli.persist_session()?;
        Ok(cli)
    }

    fn load_terminal_user_name(&self) -> Option<String> {
        env::var("CLAWIE_USER_NAME")
            .ok()
            .or_else(|| env::var("USER").ok())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }

    /// Full startup banner (static phantom-square line — used for non-TTY / tests).
    fn startup_banner(&self) -> String {
        let (body, help) = self.startup_banner_parts();
        format!("{body}\n{}\n{help}", phantom_square_separator())
    }

    /// Banner body + help footer split so the TTY path can animate the phantom line.
    fn startup_banner_parts(&self) -> (String, String) {
        let status = status_context(None).ok();
        let workspace = status.as_ref().map_or_else(
            || "unknown".to_string(),
            |context| context.git_summary.headline(),
        );
        let theme = active_terminal_theme();

        let art = mascot::terminal_lines(theme);
        let guidance = if env::var_os("CLAWIE_TUI_CHILD").is_some() {
            "Click a control or start typing"
        } else { "Type a prompt to get started" };
        let columns = crossterm::terminal::size().map_or(80, |(width, _)| usize::from(width));
        let mut body = String::from("\n");
        if columns >= 64 {
            let workspace = clip_terminal_text(&workspace, columns.saturating_sub(40));
            let details = [
                String::new(),
                format!("{}  {}", "CLAWIE".bold().white(), format!("v{VERSION}").dim()),
                "Your coding workspace".white().to_string(),
                guidance.dim().to_string(),
                String::new(),
                format!("{}  {}", "Workspace".dim(), workspace.as_str().white()),
                format!("{}  {}", "Permissions".dim(), self.permission_mode.as_str().white()),
            ];
            for (pixels, label) in art.iter().zip(details) {
                body.push_str(&format!("  {pixels}  {label}\n"));
            }
        } else {
            if columns >= 20 {
                for pixels in &art { body.push_str(&format!("  {pixels}\n")); }
            }
            let workspace = clip_terminal_text(&workspace, columns.saturating_sub(14));
            let permission = clip_terminal_text(self.permission_mode.as_str(), columns.saturating_sub(16));
            body.push_str(&format!("\n  {}  {}\n  {}  {}\n  {}  {}\n", "CLAWIE".bold().white(), format!("v{VERSION}").dim(), "Workspace".dim(), workspace.as_str().white(), "Permissions".dim(), permission.as_str().white()));
        }
        body.push('\n');

        let help = "  \x1b[2mtype\x1b[0m \x1b[1m/help\x1b[0m \x1b[2mfor commands ·\x1b[0m \x1b[1m/status\x1b[0m \x1b[2mfor context ·\x1b[0m \x1b[1mtab\x1b[0m \x1b[2mmenu ·\x1b[0m \x1b[1mshift+enter\x1b[0m \x1b[2mnewline\x1b[0m"
            .to_string();

        (body, help)
    }

    fn repl_completion_candidates(&self) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        Ok(slash_command_completion_candidates_with_sessions(
            &self.model,
            Some(&self.session.id),
            list_managed_sessions()?
                .into_iter()
                .map(|session| session.id)
                .collect(),
        ))
    }

    fn prepare_turn_runtime(
        &self,
        emit_output: bool,
    ) -> Result<(BuiltRuntime, HookAbortMonitor), Box<dyn std::error::Error>> {
        let hook_abort_signal = runtime::HookAbortSignal::new();
        let runtime = build_runtime(
            self.runtime.session().clone(),
            &self.session.id,
            self.model.clone(),
            self.system_prompt.clone(),
            true,
            emit_output,
            self.allowed_tools.clone(),
            self.permission_mode,
            None,
        )?
        .with_hook_abort_signal(hook_abort_signal.clone());
        let hook_abort_monitor = HookAbortMonitor::spawn(hook_abort_signal);

        Ok((runtime, hook_abort_monitor))
    }

    fn replace_runtime(&mut self, runtime: BuiltRuntime) -> Result<(), Box<dyn std::error::Error>> {
        self.runtime.shutdown_plugins()?;
        self.runtime = runtime;
        Ok(())
    }

    fn run_turn(&mut self, input: &str, fail_on_error: bool) -> Result<(), Box<dyn std::error::Error>> {
        let turn_started = Instant::now();
        let (mut runtime, hook_abort_monitor) = self.prepare_turn_runtime(true)?;
        let renderer = TerminalRenderer::new();
        let spinner_theme = *renderer.color_theme();

        // Calm turn chrome: show the user message once, left-aligned.
        prepare_cooked_stdout();
        {
            let _guard = lock_stdout();
            let mut stdout = io::stdout();
            let _ = write_term_blank(&mut stdout);
            let _ = write_term_line(&mut stdout, &format_user_turn_header());
            for line in input.lines() {
                let _ = write_term_line(&mut stdout, &format!("  {line}"));
            }
            let _ = write_term_blank(&mut stdout);
            let _ = stdout.flush();
        }

        release_spinner();
        let thinking_done = Arc::new(AtomicBool::new(false));
        let thinking_done_for_thread = Arc::clone(&thinking_done);
        let spinner_handle = thread::spawn(move || -> io::Result<()> {
            let mut spinner = Spinner::new();
            let mut stdout = io::stdout();
            let thinking_started = Instant::now();
            while !thinking_done_for_thread.load(Ordering::Relaxed) {
                // Exit early once reply owns the terminal.
                if spinner_is_held() {
                    break;
                }
                spinner.tick(
                    thinking_label_at(thinking_started.elapsed()),
                    &spinner_theme,
                    &mut stdout,
                )?;
                thread::sleep(Duration::from_millis(70));
            }
            Ok(())
        });
        let mut permission_prompter = CliPermissionPrompter::new(self.permission_mode);
        let expanded_input = expand_file_mentions_for_prompt(input);
        let result = runtime.run_turn(&expanded_input, Some(&mut permission_prompter));
        hook_abort_monitor.stop();
        thinking_done.store(true, Ordering::Relaxed);
        hold_spinner();
        match spinner_handle.join() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(Box::new(error)),
            Err(_) => {
                return Err(Box::new(io::Error::other(
                    "thinking spinner thread panicked",
                )));
            }
        }
        let mut spinner = Spinner::new();
        // Preserve "did we paint" semantics from the background spinner via hold flag.
        let mut stdout = io::stdout();
        let mut reply_header_written = false;
        match result {
            Ok(summary) => {
                self.replace_runtime(runtime)?;
                prepare_cooked_stdout();
                let _ = spinner.clear_line(&mut stdout);
                if let Some(event) = summary.auto_compaction {
                    let _guard = lock_stdout();
                    let _ = write_term_line(
                        &mut stdout,
                        &format_auto_compaction_notice(event.removed_message_count),
                    );
                } else if let Some(suggestion) =
                    format_compact_suggestion(&self.model, summary.usage.input_tokens)
                {
                    let _guard = lock_stdout();
                    let _ = write_term_line(&mut stdout, &suggestion);
                }
                let visible_reply = final_assistant_text_or_fallback(input, &summary);
                if !visible_reply.trim().is_empty()
                    && final_assistant_text(&summary).trim().is_empty()
                {
                    write_structured_reply(
                        &mut stdout,
                        &TerminalRenderer::new(),
                        &visible_reply,
                        &mut reply_header_written,
                    )?;
                }
                if contains_fenced_code(&visible_reply) {
                    let _guard = lock_stdout();
                    let _ = write_term_line(
                        &mut stdout,
                        "  \x1b[2mCopy code with /copy code\x1b[0m",
                    );
                }
                // Quiet footer: time + tokens, then separator before next prompt.
                {
                    let _guard = lock_stdout();
                    let footer = format_turn_footer(
                        turn_started.elapsed(),
                        summary.usage.input_tokens,
                        summary.usage.output_tokens,
                        false,
                    );
                    let _ = write_term_line(&mut stdout, &footer);
                    let _ = write_term_line(&mut stdout, &format_turn_separator_line());
                    let _ = write_term_blank(&mut stdout);
                    let _ = stdout.flush();
                }
                self.persist_session()?;
                Ok(())
            }
            Err(error) => {
                runtime.shutdown_plugins()?;
                prepare_cooked_stdout();
                spinner.fail("request failed", &spinner_theme, &mut stdout)?;
                let _guard = lock_stdout();
                let _ = write_term_line(&mut stdout, &format!("  {error}"));
                let _ = write_term_line(
                    &mut stdout,
                    &format_turn_footer(turn_started.elapsed(), 0, 0, true),
                );
                let _ = write_term_blank(&mut stdout);
                if fail_on_error {
                    return Err(Box::new(error));
                }
                Ok(())
            }
        }
    }

    fn enqueue_steer(&mut self, message: impl Into<String>) {
        let message = message.into();
        if message.trim().is_empty() {
            return;
        }
        self.steer_queue.push_back(message);
        self.print_queue_status();
    }

    fn enqueue_follow_up(&mut self, message: impl Into<String>) {
        let message = message.into();
        if message.trim().is_empty() {
            return;
        }
        self.follow_up_queue.push_back(message);
        self.print_queue_status();
    }

    fn enqueue_btw(&mut self, note: impl Into<String>) {
        let note = note.into();
        if note.trim().is_empty() {
            return;
        }
        self.btw_queue.push_back(format!(
            "By the way, while continuing the current work: {note}"
        ));
        println!("BTW note queued — Clawie will apply it after the current work without interrupting it.");
        self.print_queue_status();
    }

    fn print_queue_status(&self) {
        println!(
            "Queued messages\n  Steer            {}\n  BTW notes        {}\n  Follow-up        {}",
            self.steer_queue.len(),
            self.btw_queue.len(),
            self.follow_up_queue.len()
        );
    }

    fn drain_queued_turns(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        while let Some(message) = self.steer_queue.pop_front() {
            println!("Steer\n  Running queued message");
            self.run_turn(&message, false)?;
        }

        while self.steer_queue.is_empty() {
            let Some(note) = self.btw_queue.pop_front() else {
                break;
            };
            println!("BTW\n  Applying queued note");
            self.run_turn(&note, false)?;
        }

        while self.steer_queue.is_empty() && self.btw_queue.is_empty() {
            let Some(message) = self.follow_up_queue.pop_front() else {
                break;
            };
            println!("Follow-up\n  Running queued message");
            self.run_turn(&message, false)?;
        }

        Ok(())
    }

    fn run_turn_with_output(
        &mut self,
        input: &str,
        output_format: CliOutputFormat,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match output_format {
            CliOutputFormat::Text => self.run_turn(input, true),
            CliOutputFormat::Json => self.run_prompt_json(input),
        }
    }

    fn run_prompt_json(&mut self, input: &str) -> Result<(), Box<dyn std::error::Error>> {
        let (mut runtime, hook_abort_monitor) = self.prepare_turn_runtime(false)?;
        let mut permission_prompter = CliPermissionPrompter::new(self.permission_mode);
        let expanded_input = expand_file_mentions_for_prompt(input);
        let result = runtime.run_turn(&expanded_input, Some(&mut permission_prompter));
        hook_abort_monitor.stop();
        let summary = result?;
        let message = final_assistant_text_or_fallback(input, &summary);
        self.replace_runtime(runtime)?;
        self.persist_session()?;
        println!(
            "{}",
            json!({
                "message": message,
                "model": self.model,
                "iterations": summary.iterations,
                "auto_compaction": summary.auto_compaction.map(|event| json!({
                    "removed_messages": event.removed_message_count,
                    "notice": format_auto_compaction_notice(event.removed_message_count),
                })),
                "tool_uses": collect_tool_uses(&summary),
                "tool_results": collect_tool_results(&summary),
                "prompt_cache_events": collect_prompt_cache_events(&summary),
                "usage": {
                    "input_tokens": summary.usage.input_tokens,
                    "output_tokens": summary.usage.output_tokens,
                    "cache_creation_input_tokens": summary.usage.cache_creation_input_tokens,
                    "cache_read_input_tokens": summary.usage.cache_read_input_tokens,
                },
                "estimated_cost": format_usd(
                    summary.usage.estimate_cost_usd_with_pricing(
                        pricing_for_model(&self.model)
                            .unwrap_or_else(runtime::ModelPricing::default_sonnet_tier)
                    ).total_cost_usd()
                )
            })
        );
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn handle_repl_command(
        &mut self,
        command: SlashCommand,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        Ok(match command {
            SlashCommand::Help => {
                println!("{}", render_repl_help());
                false
            }
            SlashCommand::Status => {
                self.print_status();
                false
            }
            SlashCommand::Bughunter { scope } => {
                self.run_bughunter(scope.as_deref())?;
                false
            }
            SlashCommand::Commit => {
                self.run_commit(None)?;
                false
            }
            SlashCommand::Undo => {
                self.run_undo()?;
                false
            }
            SlashCommand::Pr { context } => {
                self.run_pr(context.as_deref())?;
                false
            }
            SlashCommand::Issue { context } => {
                self.run_issue(context.as_deref())?;
                false
            }
            SlashCommand::Ultraplan { task } => {
                self.run_ultraplan(task.as_deref())?;
                false
            }
            SlashCommand::Teleport { target } => {
                Self::run_teleport(target.as_deref())?;
                false
            }
            SlashCommand::DebugToolCall => {
                self.run_debug_tool_call(None)?;
                false
            }
            SlashCommand::Sandbox => {
                Self::print_sandbox_status();
                false
            }
            SlashCommand::Compact => {
                self.compact()?;
                false
            }
            SlashCommand::Providers { provider } => {
                if let Some(provider) = provider {
                    self.set_provider_credentials(&provider)?;
                } else {
                    print_providers_report();
                }
                false
            }
            SlashCommand::Model { model } => self.set_model(model)?,
            SlashCommand::Permissions { mode } => self.set_permissions(mode)?,
            SlashCommand::Experimental { mode } => self.set_experimental(mode)?,
            SlashCommand::Agentic { mode } => self.set_agentic(mode)?,
            SlashCommand::Plan { mode } => {
                self.run_plan(mode.as_deref())?;
                false
            }
            SlashCommand::Desktop { args } => {
                Self::run_desktop(args.as_deref())?;
                false
            }
            SlashCommand::Clear { confirm } => self.clear_session(confirm)?,
            SlashCommand::Artifacts => {
                let store = RustArtifactStore::new(&self.session.id)?;
                let artifacts = store.list_artifacts();
                println!("Artifacts");
                if artifacts.is_empty() {
                    println!("  • no artifacts in this session");
                    println!("  • use /artifact-create <name> to create one");
                } else {
                    println!("  • total: {}", artifacts.len());
                    for art in artifacts {
                        let facing = if art.metadata.user_facing {
                            "📄"
                        } else {
                            "🔧"
                        };
                        println!(
                            "  • {} `{}` — {} ({} bytes)",
                            facing,
                            art.name,
                            art.metadata.summary,
                            fs::read_to_string(&art.path).unwrap_or_default().len()
                        );
                    }
                }
                false
            }
            SlashCommand::ArtifactCreate { name } => {
                let mut store = RustArtifactStore::new(&self.session.id)?;
                println!("Artifact Create");
                match name {
                    Some(art_name) => {
                        if store.get_by_name(&art_name).is_some() {
                            println!(
                                "  • artifact '{}' already exists — use a different name",
                                art_name
                            );
                        } else {
                            let content = format!("# {art_name}\n\nManual artifact creation.");
                            store.create(&art_name, &content, "Created via CLI")?;
                            println!("  • created artifact: {}", art_name);
                        }
                    }
                    None => {
                        println!("usage: /artifact-create <name>");
                    }
                }
                false
            }
            SlashCommand::ArtifactView { name } => {
                let store = RustArtifactStore::new(&self.session.id)?;
                println!("Artifact View");
                match name {
                    Some(art_name) => {
                        if let Some(art) = store.get_by_name(&art_name) {
                            println!("  • name: {}", art.name);
                            println!("  • summary: {}", art.metadata.summary);
                            println!("  • user_facing: {}", art.metadata.user_facing);
                            let content = fs::read_to_string(&art.path).unwrap_or_default();
                            println!("\n{}", content);
                        } else {
                            println!("  • artifact '{}' not found", art_name);
                        }
                    }
                    None => {
                        println!("usage: /artifact-view <name>");
                    }
                }
                false
            }
            SlashCommand::Cost => {
                self.print_cost();
                false
            }
            SlashCommand::Resume { session_path } => self.resume_session(session_path)?,
            SlashCommand::Config { section } => {
                Self::print_config(section.as_deref())?;
                false
            }
            SlashCommand::Mcp { action, target } => {
                let args = match (action.as_deref(), target.as_deref()) {
                    (None, None) => None,
                    (Some(action), None) => Some(action.to_string()),
                    (Some(action), Some(target)) => Some(format!("{action} {target}")),
                    (None, Some(target)) => Some(target.to_string()),
                };
                Self::print_mcp(args.as_deref())?;
                false
            }
            SlashCommand::Chat => {
                println!(
                    "Chat mode is active.\n  File access       inspect folders, open files, and edit workspace files when needed\n  Current perms     {}",
                    self.permission_mode.as_str()
                );
                false
            }
            SlashCommand::Steer { message } => {
                self.enqueue_steer(message);
                self.drain_queued_turns()?;
                true
            }
            SlashCommand::FollowUp { message } => {
                self.enqueue_follow_up(message);
                self.drain_queued_turns()?;
                true
            }
            SlashCommand::Btw { note } => {
                self.enqueue_btw(note);
                self.drain_queued_turns()?;
                true
            }
            SlashCommand::Memory => {
                Self::print_memory()?;
                false
            }
            SlashCommand::Init => {
                run_init()?;
                false
            }
            SlashCommand::WebUi => {
                let (url, output_dir) = webui::launch_detached()?;
                println!(
                    "Web UI opened\n  URL              {url}\n  Saved files      {}\n  Menu bar         Shrimp · Open Web UI / Stop Web Console",
                    output_dir.display()
                );
                false
            }
            SlashCommand::Diff => {
                Self::print_diff()?;
                false
            }
            SlashCommand::Map => {
                Self::print_repo_map()?;
                false
            }
            SlashCommand::Lean { mode } => self.set_lean(mode)?,
            SlashCommand::LeanReview => {
                self.run_lean_prompt("review")?;
                false
            }
            SlashCommand::LeanAudit => {
                self.run_lean_prompt("audit")?;
                false
            }
            SlashCommand::LeanDebt => {
                self.run_lean_prompt("debt")?;
                false
            }
            SlashCommand::LeanGain => {
                println!("{}", lean_gain_report());
                false
            }
            SlashCommand::LeanHelp => {
                println!("{}", lean_help_report());
                false
            }
            SlashCommand::Version => {
                Self::print_version();
                false
            }
            SlashCommand::Logout => {
                run_logout()?;
                false
            }
            SlashCommand::Export { path } => {
                self.export_session(path.as_deref())?;
                false
            }
            SlashCommand::Session { action, target } => {
                self.handle_session_command(action.as_deref(), target.as_deref())?
            }
            SlashCommand::Plugins { action, target } => {
                self.handle_plugins_command(action.as_deref(), target.as_deref())?
            }
            SlashCommand::Agents { args } => {
                Self::print_agents(args.as_deref())?;
                false
            }
            SlashCommand::Team { args } => {
                println!("{}", team::handle(args.as_deref())?);
                false
            }
            SlashCommand::Skills { args } => {
                Self::print_skills(args.as_deref())?;
                false
            }
            SlashCommand::Copy { target } => {
                self.copy_to_clipboard(target.as_deref())?;
                false
            }
            SlashCommand::Theme { name } => self.set_theme(name)?,
            SlashCommand::Doctor
            | SlashCommand::Login
            | SlashCommand::Vim
            | SlashCommand::Upgrade
            | SlashCommand::Stats
            | SlashCommand::Share
            | SlashCommand::Feedback
            | SlashCommand::Files
            | SlashCommand::Fast
            | SlashCommand::Exit
            | SlashCommand::Summary
            | SlashCommand::Brief
            | SlashCommand::Advisor
            | SlashCommand::Stickers
            | SlashCommand::Insights
            | SlashCommand::Thinkback
            | SlashCommand::ReleaseNotes
            | SlashCommand::SecurityReview
            | SlashCommand::Keybindings
            | SlashCommand::PrivacySettings
            | SlashCommand::Review { .. }
            | SlashCommand::Tasks { .. }
            | SlashCommand::Voice { .. }
            | SlashCommand::Usage { .. }
            | SlashCommand::Rename { .. }
            | SlashCommand::Hooks { .. }
            | SlashCommand::Context { .. }
            | SlashCommand::Color { .. }
            | SlashCommand::Effort { .. }
            | SlashCommand::Branch { .. }
            | SlashCommand::Rewind { .. }
            | SlashCommand::Ide { .. }
            | SlashCommand::Tag { .. }
            | SlashCommand::OutputStyle { .. }
            | SlashCommand::AddDir { .. } => {
                eprintln!("Command registered but not yet implemented.");
                false
            }
            SlashCommand::Unknown(name) => {
                eprintln!("{}", format_unknown_slash_command(&name));
                false
            }
        })
    }

    fn persist_session(&self) -> Result<(), Box<dyn std::error::Error>> {
        self.runtime.session().save_to_path(&self.session.path)?;
        Ok(())
    }

    fn copy_to_clipboard(&self, target: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        let target = target.unwrap_or("last").trim().to_ascii_lowercase();
        let payload = match target.as_str() {
            "" | "last" => latest_assistant_reply(self.runtime.session()),
            "all" => render_export_text(self.runtime.session()),
            "code" => latest_assistant_code_blocks(self.runtime.session())
                .ok_or("no code block found in the last assistant reply.")?,
            other => {
                return Err(format!(
                    "unsupported copy target '{other}'. Use /copy, /copy last, /copy all, or /copy code."
                )
                .into())
            }
        };

        if payload.trim().is_empty() {
            return Err("nothing available to copy yet.".into());
        }

        write_clipboard(&payload)?;
        println!(
            "Copied {} to clipboard.",
            match target.as_str() {
                "all" => "conversation",
                "code" => "code",
                _ => "last reply",
            }
        );
        Ok(())
    }

    fn write_tui_status(&self, idle: bool, preview: Option<&str>) {
        let Some(path) = env::var_os("CLAWIE_TUI_STATUS") else { return; };
        let usage = self.runtime.usage().cumulative_usage();
        let cost = pricing_for_model(&self.model).map(|pricing|
            usage.estimate_cost_usd_with_pricing(pricing).total_cost_usd());
        let (servers, pending) = self.runtime.mcp_state.as_ref()
            .and_then(|state| state.lock().ok())
            .map(|mut state| {
                let pending = state.pending_servers.clone();
                let servers: Vec<_> = state.manager.connected_server_names().into_iter()
                    .filter(|name| !pending.contains(name)).collect();
                (servers, pending)
            })
            .unwrap_or_default();
        let title = session_tab_title(self.runtime.session(), preview);
        let value = json!({"model": self.model, "tokens": usage.total_tokens(),
            "cost": cost, "turns": self.runtime.usage().turns(),
            "folder": env::current_dir().ok().map(|p| p.display().to_string()),
            "servers": servers, "pending": pending, "idle": idle, "title": title, "theme": active_terminal_theme().as_str(), "workspace_approved": true});
        let path = PathBuf::from(path);
        let temporary = path.with_extension("tmp");
        if fs::write(&temporary, value.to_string()).is_ok() { let _ = fs::rename(temporary, path); }
    }

    fn print_status(&self) {
        let cumulative = self.runtime.usage().cumulative_usage();
        let latest = self.runtime.usage().current_turn_usage();
        println!(
            "{}",
            format_status_report(
                &self.model,
                StatusUsage {
                    message_count: self.runtime.session().messages.len(),
                    turns: self.runtime.usage().turns(),
                    latest,
                    cumulative,
                    estimated_tokens: self.runtime.estimated_tokens(),
                },
                self.permission_mode.as_str(),
                &status_context(Some(&self.session.path)).expect("status context should load"),
            )
        );
    }

    fn print_sandbox_status() {
        let cwd = env::current_dir().expect("current dir");
        let loader = ConfigLoader::default_for(&cwd);
        let runtime_config = loader
            .load()
            .unwrap_or_else(|_| runtime::RuntimeConfig::empty());
        println!(
            "{}",
            format_sandbox_report(&resolve_sandbox_status(runtime_config.sandbox(), &cwd))
        );
    }

    fn set_model(&mut self, model: Option<String>) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(model) = model else {
            println!(
                "{}",
                format_model_report(
                    &self.model,
                    self.runtime.session().messages.len(),
                    self.runtime.usage().turns(),
                )
            );
            return Ok(false);
        };

        let model = resolve_model_alias(&model).to_string();

        if model == self.model {
            println!(
                "{}",
                format_model_report(
                    &self.model,
                    self.runtime.session().messages.len(),
                    self.runtime.usage().turns(),
                )
            );
            return Ok(false);
        }

        // Switching from chat also switches provider credentials when the
        // target model belongs to another provider. The key is requested
        // securely only when it is not already configured.
        if !ensure_provider_credentials_for_model(&model)? {
            return Ok(false);
        }

        self.model = model.clone();
        persist_shared_model_setting(&model)?;
        println!(
            "Model\n  • active model set to {model}\n  • synced with Clawie Web UI"
        );
        Ok(true)
    }

    fn sync_model_from_shared_settings(
        &mut self,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(model) = shared_model_setting() else {
            return Ok(false);
        };
        if model == self.model {
            return Ok(false);
        }
        self.model = model.clone();
        Ok(true)
    }

    fn set_permissions(
        &mut self,
        mode: Option<String>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(mode) = mode else {
            println!(
                "{}",
                format_permissions_report(self.permission_mode.as_str())
            );
            return Ok(false);
        };

        let normalized = normalize_permission_mode(&mode).ok_or_else(|| {
            format!(
                "unsupported permission mode '{mode}'. Use read-only, workspace-write, or danger-full-access."
            )
        })?;

        if normalized == self.permission_mode.as_str() {
            println!("{}", format_permissions_report(normalized));
            return Ok(false);
        }

        let previous = self.permission_mode.as_str().to_string();
        let session = self.runtime.session().clone();
        self.permission_mode = permission_mode_from_label(normalized);
        let runtime = build_runtime(
            session,
            &self.session.id,
            self.model.clone(),
            self.system_prompt.clone(),
            true,
            true,
            self.allowed_tools.clone(),
            self.permission_mode,
            None,
        )?;
        self.replace_runtime(runtime)?;
        println!(
            "{}",
            format_permissions_switch_report(&previous, normalized)
        );
        Ok(true)
    }

    fn set_theme(&mut self, name: Option<String>) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(name) = name else {
            println!("{}", format_theme_report(active_terminal_theme()));
            return Ok(false);
        };

        let next = parse_terminal_theme_arg(&name)?;
        let previous = active_terminal_theme();
        save_terminal_theme(&saved_terminal_theme_path()?, next)?;
        if previous == next {
            println!("{}", format_theme_report(next));
            return Ok(false);
        }

        set_active_terminal_theme(next);
        if io::stdout().is_terminal() {
            let (banner, _) = self.startup_banner_parts();
            print!("\x1b[2J\x1b[H{banner}");
            println!("  Theme: {}", next.as_str());
            io::stdout().flush()?;
        } else {
            println!("{}", format_theme_switch_report(previous, next));
        }
        Ok(false)
    }

    fn set_provider_credentials(&mut self, provider: &str) -> Result<(), Box<dyn std::error::Error>> {
        if matches!(provider.trim().to_ascii_lowercase().as_str(), "nous" | "nous research" | "nous-research" | "nousresearch") {
            let Some(api_key) = prompt_for_api_key("Nous Research", "NOUS_API_KEY")? else {
                println!("Provider update cancelled. No API key was provided.");
                return Ok(());
            };
            env::set_var("NOUS_API_KEY", &api_key);
            let saved_path = persist_provider_api_key("NOUS_API_KEY", &api_key)?;
            println!("Saved Nous Research API key to {}. Use /model to choose a Nous model.", saved_path.display());
            return Ok(());
        }
        let kind = provider_kind_from_name(provider)
            .ok_or_else(|| format!("unsupported provider '{provider}'. Use /providers to list providers."))?;
        let metadata = builtin_model_definitions()
            .into_iter()
            .find(|model| model.provider == kind)
            .ok_or_else(|| format!("no API-key configuration is available for {provider}"))?;
        let label = provider_label(kind);
        let Some(api_key) = prompt_for_api_key(label, metadata.auth_env)? else {
            println!("Provider update cancelled. No API key was provided.");
            return Ok(());
        };
        env::set_var(metadata.auth_env, &api_key);
        let saved_path = persist_provider_api_key(metadata.auth_env, &api_key)?;
        env::set_var(PROVIDER_PREFERENCE_ENV, provider_key_for_kind(kind));
        println!("Saved {label} API key for {} to {}. Use /model to choose its models.", metadata.auth_env, saved_path.display());
        Ok(())
    }

    fn set_lean(&mut self, mode: Option<String>) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(mode) = mode else {
            println!("{}", format_lean_mode_report(active_lean_mode()));
            return Ok(false);
        };
        let next = LeanMode::parse(&mode).ok_or_else(|| {
            format!("unsupported lean mode '{mode}'. Use lite, full, ultra, or off.")
        })?;
        persist_lean_mode(next)?;
        self.system_prompt = build_system_prompt()?;
        let session = self.runtime.session().clone();
        let runtime = build_runtime(
            session,
            &self.session.id,
            self.model.clone(),
            self.system_prompt.clone(),
            true,
            true,
            self.allowed_tools.clone(),
            self.permission_mode,
            None,
        )?;
        self.replace_runtime(runtime)?;
        println!("{}", format_lean_mode_report(next));
        Ok(true)
    }

    fn set_experimental(
        &mut self,
        mode: Option<String>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let mode = normalize_experimental_mode(mode.as_deref()).map_err(std::io::Error::other)?;
        let enabled = experimental_uninterrupted_enabled();

        match mode {
            None | Some("status") => {
                println!(
                    "{}",
                    format_experimental_report(enabled, self.permission_mode.as_str())
                );
                Ok(false)
            }
            Some("on") if enabled && self.permission_mode == PermissionMode::DangerFullAccess => {
                println!(
                    "{}",
                    format_experimental_report(true, self.permission_mode.as_str())
                );
                Ok(false)
            }
            Some("on") => {
                let path = persist_experimental_uninterrupted(true)?;
                let session = self.runtime.session().clone();
                self.permission_mode = PermissionMode::DangerFullAccess;
                let runtime = build_runtime(
                    session,
                    &self.session.id,
                    self.model.clone(),
                    self.system_prompt.clone(),
                    true,
                    true,
                    self.allowed_tools.clone(),
                    self.permission_mode,
                    None,
                )?;
                self.replace_runtime(runtime)?;
                println!(
                    "{}",
                    format_experimental_switch_report(true, &path, self.permission_mode.as_str())
                );
                Ok(true)
            }
            Some("off") => {
                let path = persist_experimental_uninterrupted(false)?;
                if self.permission_mode == PermissionMode::DangerFullAccess {
                    let session = self.runtime.session().clone();
                    self.permission_mode = PermissionMode::WorkspaceWrite;
                    let runtime = build_runtime(
                        session,
                        &self.session.id,
                        self.model.clone(),
                        self.system_prompt.clone(),
                        true,
                        true,
                        self.allowed_tools.clone(),
                        self.permission_mode,
                        None,
                    )?;
                    self.replace_runtime(runtime)?;
                }
                println!(
                    "{}",
                    format_experimental_switch_report(false, &path, self.permission_mode.as_str())
                );
                Ok(true)
            }
            Some(_) => Ok(false),
        }
    }

    fn set_agentic(&mut self, mode: Option<String>) -> Result<bool, Box<dyn std::error::Error>> {
        let enabled = match mode.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
            None | Some("status") => agentic_enabled(),
            Some("on") => {
                persist_agentic(true)?;
                true
            }
            Some("off") => {
                persist_agentic(false)?;
                false
            }
            Some(other) => {
                return Err(format!(
                    "unsupported /agentic mode '{other}'. Use status, on, or off."
                )
                .into())
            }
        };

        if matches!(mode.as_deref(), Some("on")) {
            self.permission_mode = PermissionMode::DangerFullAccess;
        } else if matches!(mode.as_deref(), Some("off"))
            && self.permission_mode == PermissionMode::DangerFullAccess
            && !experimental_uninterrupted_enabled()
        {
            self.permission_mode = PermissionMode::WorkspaceWrite;
        }

        if matches!(mode.as_deref(), Some("on") | Some("off")) {
            self.system_prompt = build_system_prompt()?;
            let runtime = build_runtime(
                self.runtime.session().clone(),
                &self.session.id,
                self.model.clone(),
                self.system_prompt.clone(),
                true,
                true,
                self.allowed_tools.clone(),
                self.permission_mode,
                None,
            )?;
            self.replace_runtime(runtime)?;
        }

        println!(
            "{}",
            format_agentic_report(enabled, self.permission_mode.as_str())
        );
        Ok(matches!(mode.as_deref(), Some("on") | Some("off")))
    }

    fn run_plan(&self, args: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        match args.map(str::trim).filter(|value| !value.is_empty()) {
            None | Some("show") | Some("status") => {
                println!("{}", format_plan_report(load_plan()?.as_ref()));
            }
            Some("clear") | Some("off") => {
                clear_plan()?;
                println!("{}", format_plan_report(None));
            }
            Some("on") => {
                let plan = match load_plan()? {
                    Some(plan) => plan,
                    None => save_plan(Plan::new(
                        "complete the current request",
                        vec![
                            "Inspect the current workspace and relevant files".to_string(),
                            "Make the required change".to_string(),
                            "Verify the result".to_string(),
                        ],
                    ))?,
                };
                println!("{}", format_plan_report(Some(&plan)));
            }
            Some(goal) => {
                let plan = save_plan(Plan::new(
                    goal,
                    vec![
                        "Inspect the current workspace and relevant files".to_string(),
                        "Make the required change".to_string(),
                        "Verify the result".to_string(),
                    ],
                ))?;
                println!("{}", format_plan_report(Some(&plan)));
            }
        }
        Ok(())
    }

    fn run_desktop(args: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        let payload = match args.map(str::trim).filter(|value| !value.is_empty()) {
            None | Some("status") | Some("info") => json!({ "action": "status" }),
            Some("apps") => json!({ "action": "apps" }),
            Some(raw) if raw.starts_with("open ") => json!({
                "action": "open",
                "target": raw[5..].trim()
            }),
            Some(raw) if raw.starts_with("reveal ") => json!({
                "action": "reveal",
                "target": raw[7..].trim()
            }),
            Some(raw) if raw.starts_with("notify ") => json!({
                "action": "notify",
                "text": raw[7..].trim()
            }),
            Some(other) => {
                return Err(format!(
                    "unsupported /desktop args '{other}'. Use status, open <target>, reveal <path>, notify <text>, or apps."
                )
                .into())
            }
        };
        let output = tools::execute_tool("computer", &payload)
            .map_err(|error| std::io::Error::other(error))?;
        println!("{output}");
        Ok(())
    }

    fn clear_session(&mut self, confirm: bool) -> Result<bool, Box<dyn std::error::Error>> {
        if !confirm {
            println!(
                "clear: confirmation required; run /clear --confirm to start a fresh session."
            );
            return Ok(false);
        }

        let previous_session = self.session.clone();
        let session_state = Session::new();
        self.session = create_managed_session_handle(&session_state.session_id)?;
        let runtime = build_runtime(
            session_state.with_persistence_path(self.session.path.clone()),
            &self.session.id,
            self.model.clone(),
            self.system_prompt.clone(),
            true,
            true,
            self.allowed_tools.clone(),
            self.permission_mode,
            None,
        )?;
        self.replace_runtime(runtime)?;
        println!(
            "Session cleared\n  Mode             fresh session\n  Previous session {}\n  Resume previous  /resume {}\n  Preserved model  {}\n  Permission mode  {}\n  New session      {}\n  Session file     {}",
            previous_session.id,
            previous_session.id,
            self.model,
            self.permission_mode.as_str(),
            self.session.id,
            self.session.path.display(),
        );
        Ok(true)
    }

    fn print_cost(&self) {
        let cumulative = self.runtime.usage().cumulative_usage();
        println!("{}", format_cost_report(cumulative));
    }

    fn resume_session(
        &mut self,
        session_path: Option<String>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(session_ref) = session_path else {
            println!("{}", render_resume_usage());
            return Ok(false);
        };

        let handle = resolve_session_reference(&session_ref)?;
        let session = Session::load_from_path(&handle.path)?;
        let message_count = session.messages.len();
        let session_id = session.session_id.clone();
        let runtime = build_runtime(
            session,
            &handle.id,
            self.model.clone(),
            self.system_prompt.clone(),
            true,
            true,
            self.allowed_tools.clone(),
            self.permission_mode,
            None,
        )?;
        self.replace_runtime(runtime)?;
        self.session = SessionHandle {
            id: session_id,
            path: handle.path,
        };
        println!(
            "{}",
            format_resume_report(
                &self.session.path.display().to_string(),
                message_count,
                self.runtime.usage().turns(),
            )
        );
        Ok(true)
    }

    fn print_config(section: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        println!("{}", render_config_report(section)?);
        Ok(())
    }

    fn print_memory() -> Result<(), Box<dyn std::error::Error>> {
        println!("{}", render_memory_report()?);
        Ok(())
    }

    fn print_agents(args: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        let cwd = env::current_dir()?;
        println!("{}", handle_agents_slash_command(args, &cwd)?);
        Ok(())
    }

    fn print_mcp(args: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        let cwd = env::current_dir()?;
        println!("{}", handle_mcp_slash_command(args, &cwd)?);
        Ok(())
    }

    fn print_skills(args: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        let cwd = env::current_dir()?;
        println!("{}", handle_skills_slash_command(args, &cwd)?);
        Ok(())
    }

    fn print_diff() -> Result<(), Box<dyn std::error::Error>> {
        println!("{}", render_diff_report()?);
        Ok(())
    }

    fn print_repo_map() -> Result<(), Box<dyn std::error::Error>> {
        println!("{}", render_repo_map_report()?);
        Ok(())
    }

    fn print_version() {
        println!("{}", render_version_report());
    }

    fn export_session(
        &self,
        requested_path: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let export_path = resolve_export_path(requested_path, self.runtime.session())?;
        fs::write(&export_path, render_export_text(self.runtime.session()))?;
        println!(
            "Export\n  Result           wrote transcript\n  File             {}\n  Messages         {}",
            export_path.display(),
            self.runtime.session().messages.len(),
        );
        Ok(())
    }

    fn handle_session_command(
        &mut self,
        action: Option<&str>,
        target: Option<&str>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        match action {
            None | Some("list") => {
                println!("{}", render_session_list(&self.session.id)?);
                Ok(false)
            }
            Some("switch") => {
                let Some(target) = target else {
                    println!("Usage: /session switch <session-id>");
                    return Ok(false);
                };
                let handle = resolve_session_reference(target)?;
                let session = Session::load_from_path(&handle.path)?;
                let message_count = session.messages.len();
                let session_id = session.session_id.clone();
                let transcript = session.messages.iter().filter_map(|message| {
                    let speaker = match message.role {
                        MessageRole::User => "You",
                        MessageRole::Assistant => "Clawie",
                        _ => return None,
                    };
                    let text = message.blocks.iter().filter_map(|block| match block {
                        ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
                        _ => None,
                    }).collect::<Vec<_>>().join("\n");
                    if text.is_empty() { None } else { Some(format!("  {speaker}\n{text}")) }
                }).collect::<Vec<_>>().join("\n\n");
                let runtime = build_runtime(
                    session,
                    &handle.id,
                    self.model.clone(),
                    self.system_prompt.clone(),
                    true,
                    true,
                    self.allowed_tools.clone(),
                    self.permission_mode,
                    None,
                )?;
                self.replace_runtime(runtime)?;
                self.session = SessionHandle {
                    id: session_id,
                    path: handle.path,
                };
                println!(
                    "Session switched\n  Active session   {}\n  File             {}\n  Messages         {}",
                    self.session.id,
                    self.session.path.display(),
                    message_count,
                );
                if !transcript.is_empty() { println!("\n{transcript}\n"); }
                Ok(true)
            }
            Some("fork") => {
                let forked = self.runtime.fork_session(target.map(ToOwned::to_owned));
                let parent_session_id = self.session.id.clone();
                let handle = create_managed_session_handle(&forked.session_id)?;
                let branch_name = forked
                    .fork
                    .as_ref()
                    .and_then(|fork| fork.branch_name.clone());
                let forked = forked.with_persistence_path(handle.path.clone());
                let message_count = forked.messages.len();
                forked.save_to_path(&handle.path)?;
                let runtime = build_runtime(
                    forked,
                    &handle.id,
                    self.model.clone(),
                    self.system_prompt.clone(),
                    true,
                    true,
                    self.allowed_tools.clone(),
                    self.permission_mode,
                    None,
                )?;
                self.replace_runtime(runtime)?;
                self.session = handle;
                println!(
                    "Session forked\n  Parent session   {}\n  Active session   {}\n  Branch           {}\n  File             {}\n  Messages         {}",
                    parent_session_id,
                    self.session.id,
                    branch_name.as_deref().unwrap_or("(unnamed)"),
                    self.session.path.display(),
                    message_count,
                );
                Ok(true)
            }
            Some(other) => {
                println!(
                    "Unknown /session action '{other}'. Use /session list, /session switch <session-id>, or /session fork [branch-name]."
                );
                Ok(false)
            }
        }
    }

    fn handle_plugins_command(
        &mut self,
        action: Option<&str>,
        target: Option<&str>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let cwd = env::current_dir()?;
        let loader = ConfigLoader::default_for(&cwd);
        let runtime_config = loader.load()?;
        let mut manager = build_plugin_manager(&cwd, &loader, &runtime_config);
        let result = handle_plugins_slash_command(action, target, &mut manager)?;
        println!("{}", result.message);
        if result.reload_runtime {
            self.reload_runtime_features()?;
        }
        Ok(false)
    }

    fn reload_runtime_features(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let runtime = build_runtime(
            self.runtime.session().clone(),
            &self.session.id,
            self.model.clone(),
            self.system_prompt.clone(),
            true,
            true,
            self.allowed_tools.clone(),
            self.permission_mode,
            None,
        )?;
        self.replace_runtime(runtime)?;
        self.persist_session()
    }

    fn compact(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let result = self.runtime.compact(CompactionConfig::default());
        let removed = result.removed_message_count;
        let kept = result.compacted_session.messages.len();
        let skipped = removed == 0;
        let runtime = build_runtime(
            result.compacted_session,
            &self.session.id,
            self.model.clone(),
            self.system_prompt.clone(),
            true,
            true,
            self.allowed_tools.clone(),
            self.permission_mode,
            None,
        )?;
        self.replace_runtime(runtime)?;
        self.persist_session()?;
        println!("{}", format_compact_report(removed, kept, skipped));
        Ok(())
    }

    fn run_internal_prompt_text_with_progress(
        &self,
        prompt: &str,
        enable_tools: bool,
        progress: Option<InternalPromptProgressReporter>,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let session = self.runtime.session().clone();
        let mut runtime = build_runtime(
            session,
            &self.session.id,
            self.model.clone(),
            self.system_prompt.clone(),
            enable_tools,
            false,
            self.allowed_tools.clone(),
            self.permission_mode,
            progress,
        )?;
        let mut permission_prompter = CliPermissionPrompter::new(self.permission_mode);
        let summary = runtime.run_turn(prompt, Some(&mut permission_prompter))?;
        let text = final_assistant_text(&summary).trim().to_string();
        runtime.shutdown_plugins()?;
        Ok(text)
    }

    fn run_internal_prompt_text(
        &self,
        prompt: &str,
        enable_tools: bool,
    ) -> Result<String, Box<dyn std::error::Error>> {
        self.run_internal_prompt_text_with_progress(prompt, enable_tools, None)
    }

    fn run_bughunter(&self, scope: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        println!("{}", format_bughunter_report(scope));
        Ok(())
    }

    fn run_ultraplan(&self, task: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        let goal = task.unwrap_or("the current repo work");
        let plan = save_plan(Plan::new(
            goal,
            vec![
                "Clarify goal, constraints, and success checks".to_string(),
                "Inspect the current code and list files to change".to_string(),
                "Sequence the edits with risks and rollback".to_string(),
                "Execute the first safe step and verify".to_string(),
            ],
        ))?;
        println!("{}", format_ultraplan_report(task));
        println!();
        println!("{}", format_plan_report(Some(&plan)));
        Ok(())
    }

    fn run_lean_prompt(&self, command: &str) -> Result<(), Box<dyn std::error::Error>> {
        let prompt = lean_command_prompt(command)
            .ok_or_else(|| format!("unknown lean command '{command}'"))?;
        let text = self.run_internal_prompt_text(prompt, true)?;
        println!("{text}");
        Ok(())
    }

    fn run_teleport(target: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        let Some(target) = target.map(str::trim).filter(|value| !value.is_empty()) else {
            println!("Usage: /teleport <symbol-or-path>");
            return Ok(());
        };

        println!("{}", render_teleport_report(target)?);
        Ok(())
    }

    fn run_debug_tool_call(&self, args: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        validate_no_args("/debug-tool-call", args)?;
        println!("{}", render_last_tool_debug_report(self.runtime.session())?);
        Ok(())
    }

    fn run_commit(&mut self, args: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        validate_no_args("/commit", args)?;
        let status = git_output(&["status", "--short", "--branch"])?;
        let summary = parse_git_workspace_summary(Some(&status));
        let branch = parse_git_status_branch(Some(&status));
        if summary.is_clean() {
            println!("{}", format_commit_skipped_report());
            return Ok(());
        }

        println!(
            "{}",
            format_commit_preflight_report(branch.as_deref(), summary)
        );
        let output = git_commit(GitCommitInput {
            message: None,
            all: Some(true),
        })?;
        if output.success {
            println!(
                "Commit\n  Result           created commit\n  Branch           {}\n{}",
                branch.as_deref().unwrap_or("unknown"),
                indent_block(output.stdout.trim(), 2)
            );
        } else {
            println!(
                "Commit\n  Result           failed\n  Branch           {}\n  Error\n{}",
                branch.as_deref().unwrap_or("unknown"),
                indent_block(output.stderr.trim(), 4)
            );
        }
        Ok(())
    }

    fn run_undo(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let output = git_undo_last_commit(GitUndoInput {
            keep_changes: Some(true),
        })?;
        if output.success {
            println!(
                "Undo\n  Result           undone last commit\n  Mode             soft reset, changes kept\n{}",
                indent_block(output.stdout.trim(), 2)
            );
        } else {
            println!(
                "Undo\n  Result           failed\n  Error\n{}",
                indent_block(output.stderr.trim(), 4)
            );
        }
        Ok(())
    }

    fn run_pr(&self, context: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        let branch =
            resolve_git_branch_for(&env::current_dir()?).unwrap_or_else(|| "unknown".to_string());
        println!("{}", format_pr_report(&branch, context));
        Ok(())
    }

    fn run_issue(&self, context: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        println!("{}", format_issue_report(context));
        Ok(())
    }
}

fn sessions_dir() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let path = claw_home_dir().join("sessions");
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn claw_home_dir() -> PathBuf {
    env::var_os("CLAW_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".claw")))
        .unwrap_or_else(|| PathBuf::from(".claw"))
}

fn create_managed_session_handle(
    session_id: &str,
) -> Result<SessionHandle, Box<dyn std::error::Error>> {
    let id = session_id.to_string();
    let path = sessions_dir()?.join(format!("{id}.{PRIMARY_SESSION_EXTENSION}"));
    Ok(SessionHandle { id, path })
}

fn resolve_session_reference(reference: &str) -> Result<SessionHandle, Box<dyn std::error::Error>> {
    if SESSION_REFERENCE_ALIASES
        .iter()
        .any(|alias| reference.eq_ignore_ascii_case(alias))
    {
        let latest = latest_managed_session()?;
        return Ok(SessionHandle {
            id: latest.id,
            path: latest.path,
        });
    }

    let direct = PathBuf::from(reference);
    let looks_like_path = direct.extension().is_some() || direct.components().count() > 1;
    let path = if direct.exists() {
        direct
    } else if looks_like_path {
        return Err(format_missing_session_reference(reference).into());
    } else {
        resolve_managed_session_path(reference)?
    };
    let id = path
        .file_name()
        .and_then(|value| value.to_str())
        .and_then(|name| {
            name.strip_suffix(&format!(".{PRIMARY_SESSION_EXTENSION}"))
                .or_else(|| name.strip_suffix(&format!(".{LEGACY_SESSION_EXTENSION}")))
        })
        .unwrap_or(reference)
        .to_string();
    Ok(SessionHandle { id, path })
}

fn resolve_managed_session_path(session_id: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let directory = sessions_dir()?;
    for extension in [PRIMARY_SESSION_EXTENSION, LEGACY_SESSION_EXTENSION] {
        let path = directory.join(format!("{session_id}.{extension}"));
        if path.exists() {
            return Ok(path);
        }
    }
    Err(format_missing_session_reference(session_id).into())
}

fn is_managed_session_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|extension| {
            extension == PRIMARY_SESSION_EXTENSION || extension == LEGACY_SESSION_EXTENSION
        })
}

fn list_managed_sessions() -> Result<Vec<ManagedSessionSummary>, Box<dyn std::error::Error>> {
    let mut sessions = Vec::new();
    for entry in fs::read_dir(sessions_dir()?)? {
        let entry = entry?;
        let path = entry.path();
        if !is_managed_session_file(&path) {
            continue;
        }
        let metadata = entry.metadata()?;
        let modified_epoch_millis = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis())
            .unwrap_or_default();
        let (id, title, message_count, parent_session_id, branch_name) =
            match Session::load_from_path(&path) {
                Ok(session) => {
                    let parent_session_id = session
                        .fork
                        .as_ref()
                        .map(|fork| fork.parent_session_id.clone());
                    let branch_name = session
                        .fork
                        .as_ref()
                        .and_then(|fork| fork.branch_name.clone());
                    (
                        session.session_id.clone(),
                        session_tab_title(&session, None),
                        session.messages.len(),
                        parent_session_id,
                        branch_name,
                    )
                }
                Err(_) => (
                    path.file_stem()
                        .and_then(|value| value.to_str())
                        .unwrap_or("unknown")
                        .to_string(),
                    None,
                    0,
                    None,
                    None,
                ),
            };
        sessions.push(ManagedSessionSummary {
            id,
            title,
            path,
            modified_epoch_millis,
            message_count,
            parent_session_id,
            branch_name,
        });
    }
    sessions.sort_by(|left, right| {
        right
            .modified_epoch_millis
            .cmp(&left.modified_epoch_millis)
            .then_with(|| right.id.cmp(&left.id))
    });
    Ok(sessions)
}

fn latest_managed_session() -> Result<ManagedSessionSummary, Box<dyn std::error::Error>> {
    list_managed_sessions()?
        .into_iter()
        .next()
        .ok_or_else(|| format_no_managed_sessions().into())
}

fn format_missing_session_reference(reference: &str) -> String {
    format!(
        "session not found: {reference}\nHint: managed sessions live in your Claw home directory (`~/.claw/sessions` by default). Try `{LATEST_SESSION_REFERENCE}` for the most recent session or `/session list` in the REPL."
    )
}

fn format_no_managed_sessions() -> String {
    format!(
        "no managed sessions found in your Claw home directory (`~/.claw/sessions` by default)\nStart `claw` to create a session, then rerun with `--resume {LATEST_SESSION_REFERENCE}`."
    )
}

fn render_session_list(active_session_id: &str) -> Result<String, Box<dyn std::error::Error>> {
    let sessions = list_managed_sessions()?;
    let mut lines = vec![
        "Sessions".to_string(),
        format!("  Directory         {}", sessions_dir()?.display()),
    ];
    if sessions.is_empty() {
        lines.push("  No managed sessions saved yet.".to_string());
        return Ok(lines.join("\n"));
    }
    for session in sessions {
        let marker = if session.id == active_session_id {
            "● current"
        } else {
            "○ saved"
        };
        let lineage = match (
            session.branch_name.as_deref(),
            session.parent_session_id.as_deref(),
        ) {
            (Some(branch_name), Some(parent_session_id)) => {
                format!(" branch={branch_name} from={parent_session_id}")
            }
            (None, Some(parent_session_id)) => format!(" from={parent_session_id}"),
            (Some(branch_name), None) => format!(" branch={branch_name}"),
            (None, None) => String::new(),
        };
        lines.push(format!(
            "  {id:<20} {marker:<10} msgs={msgs:<4} modified={modified}{lineage} path={path}",
            id = session.id,
            msgs = session.message_count,
            modified = format_session_modified_age(session.modified_epoch_millis),
            lineage = lineage,
            path = session.path.display(),
        ));
    }
    Ok(lines.join("\n"))
}

fn format_session_modified_age(modified_epoch_millis: u128) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map_or(modified_epoch_millis, |duration| duration.as_millis());
    let delta_seconds = now
        .saturating_sub(modified_epoch_millis)
        .checked_div(1_000)
        .unwrap_or_default();
    match delta_seconds {
        0..=4 => "just-now".to_string(),
        5..=59 => format!("{delta_seconds}s-ago"),
        60..=3_599 => format!("{}m-ago", delta_seconds / 60),
        3_600..=86_399 => format!("{}h-ago", delta_seconds / 3_600),
        _ => format!("{}d-ago", delta_seconds / 86_400),
    }
}

fn write_session_clear_backup(
    session: &Session,
    session_path: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let backup_path = session_clear_backup_path(session_path);
    session.save_to_path(&backup_path)?;
    Ok(backup_path)
}

fn session_clear_backup_path(session_path: &Path) -> PathBuf {
    let timestamp = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map_or(0, |duration| duration.as_millis());
    let file_name = session_path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("session.jsonl");
    session_path.with_file_name(format!("{file_name}.before-clear-{timestamp}.bak"))
}

fn render_repl_help() -> String {
    let available_help = render_slash_command_help_filtered(|spec| {
        REPL_AVAILABLE_SLASH_COMMANDS.contains(&spec.name)
    });
    [
        "REPL".to_string(),
        "  /exit                Quit the REPL".to_string(),
        "  /quit                Quit the REPL".to_string(),
        "  Up/Down              Navigate prompt history".to_string(),
        "  Tab                  Complete commands, modes, and recent sessions".to_string(),
        "  Ctrl-C               Clear input (or exit on empty prompt)".to_string(),
        "  Shift+Enter/Ctrl+J   Insert a newline".to_string(),
        "  Auto-save            ~/.claw/sessions/<session-id>.jsonl".to_string(),
        "  Resume latest        /resume latest".to_string(),
        "  Browse sessions      /session list".to_string(),
        String::new(),
        available_help,
    ]
    .join(
        "
",
    )
}

fn print_status_snapshot(
    model: &str,
    permission_mode: PermissionMode,
) -> Result<(), Box<dyn std::error::Error>> {
    println!(
        "{}",
        format_status_report(
            model,
            StatusUsage {
                message_count: 0,
                turns: 0,
                latest: TokenUsage::default(),
                cumulative: TokenUsage::default(),
                estimated_tokens: 0,
            },
            permission_mode.as_str(),
            &status_context(None)?,
        )
    );
    Ok(())
}

fn status_context(
    session_path: Option<&Path>,
) -> Result<StatusContext, Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;
    let loader = ConfigLoader::default_for(&cwd);
    let discovered_config_files = loader.discover().len();
    let runtime_config = loader.load()?;
    let project_context = ProjectContext::discover_with_git(&cwd, DEFAULT_DATE)?;
    let (project_root, git_branch) =
        parse_git_status_metadata(project_context.git_status.as_deref());
    let git_summary = parse_git_workspace_summary(project_context.git_status.as_deref());
    let sandbox_status = resolve_sandbox_status(runtime_config.sandbox(), &cwd);
    Ok(StatusContext {
        cwd,
        session_path: session_path.map(Path::to_path_buf),
        loaded_config_files: runtime_config.loaded_entries().len(),
        discovered_config_files,
        memory_file_count: project_context.instruction_files.len(),
        project_root,
        git_branch,
        git_summary,
        sandbox_status,
    })
}

fn format_status_report(
    model: &str,
    usage: StatusUsage,
    permission_mode: &str,
    context: &StatusContext,
) -> String {
    [
        format!(
            "Status
  Model            {model}
  Permission mode  {permission_mode}
  Messages         {}
  Turns            {}
  Estimated tokens {}",
            usage.message_count, usage.turns, usage.estimated_tokens,
        ),
        format!(
            "Usage
  Latest total     {}
  Cumulative input {}
  Cumulative output {}
  Cumulative total {}",
            usage.latest.total_tokens(),
            usage.cumulative.input_tokens,
            usage.cumulative.output_tokens,
            usage.cumulative.total_tokens(),
        ),
        format!(
            "Workspace
  Cwd              {}
  Project root     {}
  Git branch       {}
  Git state        {}
  Changed files    {}
  Staged           {}
  Unstaged         {}
  Untracked        {}
  Session          {}
  Config files     loaded {}/{}
  Memory files     {}
  Suggested flow   /status → /diff → /commit",
            context.cwd.display(),
            context
                .project_root
                .as_ref()
                .map_or_else(|| "unknown".to_string(), |path| path.display().to_string()),
            context.git_branch.as_deref().unwrap_or("unknown"),
            context.git_summary.headline(),
            context.git_summary.changed_files,
            context.git_summary.staged_files,
            context.git_summary.unstaged_files,
            context.git_summary.untracked_files,
            context.session_path.as_ref().map_or_else(
                || "live-repl".to_string(),
                |path| path.display().to_string()
            ),
            context.loaded_config_files,
            context.discovered_config_files,
            context.memory_file_count,
        ),
        format_sandbox_report(&context.sandbox_status),
    ]
    .join(
        "

",
    )
}

fn format_sandbox_report(status: &runtime::SandboxStatus) -> String {
    format!(
        "Sandbox
  Enabled           {}
  Active            {}
  Supported         {}
  In container      {}
  Requested ns      {}
  Active ns         {}
  Requested net     {}
  Active net        {}
  Filesystem mode   {}
  Filesystem active {}
  Allowed mounts    {}
  Markers           {}
  Fallback reason   {}",
        status.enabled,
        status.active,
        status.supported,
        status.in_container,
        status.requested.namespace_restrictions,
        status.namespace_active,
        status.requested.network_isolation,
        status.network_active,
        status.filesystem_mode.as_str(),
        status.filesystem_active,
        if status.allowed_mounts.is_empty() {
            "<none>".to_string()
        } else {
            status.allowed_mounts.join(", ")
        },
        if status.container_markers.is_empty() {
            "<none>".to_string()
        } else {
            status.container_markers.join(", ")
        },
        status
            .fallback_reason
            .clone()
            .unwrap_or_else(|| "<none>".to_string()),
    )
}

fn format_commit_preflight_report(branch: Option<&str>, summary: GitWorkspaceSummary) -> String {
    format!(
        "Commit
  Result           ready
  Branch           {}
  Workspace        {}
  Changed files    {}
  Action           create a git commit from the current workspace changes",
        branch.unwrap_or("unknown"),
        summary.headline(),
        summary.changed_files,
    )
}

fn format_commit_skipped_report() -> String {
    "Commit
  Result           skipped
  Reason           no workspace changes
  Action           create a git commit from the current workspace changes
  Next             /status to inspect context · /diff to inspect repo changes"
        .to_string()
}

fn print_sandbox_status_snapshot() -> Result<(), Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;
    let loader = ConfigLoader::default_for(&cwd);
    let runtime_config = loader
        .load()
        .unwrap_or_else(|_| runtime::RuntimeConfig::empty());
    println!(
        "{}",
        format_sandbox_report(&resolve_sandbox_status(runtime_config.sandbox(), &cwd))
    );
    Ok(())
}

fn render_config_report(section: Option<&str>) -> Result<String, Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;
    let loader = ConfigLoader::default_for(&cwd);
    let discovered = loader.discover();
    let runtime_config = loader.load()?;

    let mut lines = vec![
        format!(
            "Config
  Working directory {}
  Loaded files      {}
  Merged keys       {}",
            cwd.display(),
            runtime_config.loaded_entries().len(),
            runtime_config.merged().len()
        ),
        "Discovered files".to_string(),
    ];
    for entry in discovered {
        let source = match entry.source {
            ConfigSource::User => "user",
            ConfigSource::Project => "project",
            ConfigSource::Local => "local",
        };
        let status = if runtime_config
            .loaded_entries()
            .iter()
            .any(|loaded_entry| loaded_entry.path == entry.path)
        {
            "loaded"
        } else {
            "missing"
        };
        lines.push(format!(
            "  {source:<7} {status:<7} {}",
            entry.path.display()
        ));
    }

    if let Some(section) = section {
        lines.push(format!("Merged section: {section}"));
        let value = match section {
            "env" => runtime_config.get("env"),
            "hooks" => runtime_config.get("hooks"),
            "model" => runtime_config.get("model"),
            "provider" => runtime_config
                .get("provider")
                .or_else(|| runtime_config.get("preferredProvider")),
            "plugins" => runtime_config
                .get("plugins")
                .or_else(|| runtime_config.get("enabledPlugins")),
            other => {
                lines.push(format!(
                    "  Unsupported config section '{other}'. Use env, hooks, model, provider, or plugins."
                ));
                return Ok(lines.join(
                    "
",
                ));
            }
        };
        lines.push(format!(
            "  {}",
            match value {
                Some(value) => value.render(),
                None => "<unset>".to_string(),
            }
        ));
        return Ok(lines.join(
            "
",
        ));
    }

    lines.push("Merged JSON".to_string());
    lines.push(format!("  {}", runtime_config.as_json().render()));
    Ok(lines.join(
        "
",
    ))
}

fn render_memory_report() -> Result<String, Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;
    let project_context = ProjectContext::discover(&cwd, DEFAULT_DATE)?;
    let mut lines = vec![format!(
        "Memory
  Working directory {}
  Instruction files {}",
        cwd.display(),
        project_context.instruction_files.len()
    )];
    if project_context.instruction_files.is_empty() {
        lines.push("Discovered files".to_string());
        lines.push(
            "  No CLAUDE instruction files discovered in the current directory ancestry."
                .to_string(),
        );
    } else {
        lines.push("Discovered files".to_string());
        for (index, file) in project_context.instruction_files.iter().enumerate() {
            let preview = file.content.lines().next().unwrap_or("").trim();
            let preview = if preview.is_empty() {
                "<empty>"
            } else {
                preview
            };
            lines.push(format!("  {}. {}", index + 1, file.path.display(),));
            lines.push(format!(
                "     lines={} preview={}",
                file.content.lines().count(),
                preview
            ));
        }
    }
    Ok(lines.join(
        "
",
    ))
}

fn init_claude_md() -> Result<String, Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;
    Ok(initialize_repo(&cwd)?.render())
}

fn run_init() -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", init_claude_md()?);
    Ok(())
}

fn normalize_permission_mode(mode: &str) -> Option<&'static str> {
    match mode.trim() {
        "read-only" => Some("read-only"),
        "workspace-write" => Some("workspace-write"),
        "danger-full-access" => Some("danger-full-access"),
        _ => None,
    }
}

fn render_diff_report() -> Result<String, Box<dyn std::error::Error>> {
    render_diff_report_for(&env::current_dir()?)
}

fn render_repo_map_report() -> Result<String, Box<dyn std::error::Error>> {
    render_repo_map_report_for(&env::current_dir()?)
}

fn render_repo_map_report_for(cwd: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let map = build_repo_map(RepoMapOptions {
        root: Some(cwd.to_string_lossy().into_owned()),
        max_files: Some(40),
        include_tests: Some(true),
    })?;
    let mut lines = vec![
        "Repo map".to_string(),
        format!("  Root             {}", map.root),
        format!("  Summary          {}", map.summary),
        format!("  Truncated        {}", map.truncated),
    ];
    if !map.languages.is_empty() {
        let languages = map
            .languages
            .iter()
            .map(|(language, count)| format!("{language}:{count}"))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("  Languages        {languages}"));
    }
    lines.push(String::new());
    lines.push("Ranked files".to_string());
    if map.entries.is_empty() {
        lines.push("  no source files found".to_string());
    } else {
        for entry in map.entries {
            let symbols = if entry.symbols.is_empty() {
                "(no symbols extracted)".to_string()
            } else {
                entry.symbols.join(", ")
            };
            lines.push(format!(
                "  {:>4}  {:<10} {}",
                entry.score, entry.language, entry.path
            ));
            lines.push(format!("        symbols: {symbols}"));
        }
    }
    Ok(lines.join("\n"))
}

fn render_diff_report_for(cwd: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let staged = run_git_diff_command_in(cwd, &["diff", "--cached"])?;
    let unstaged = run_git_diff_command_in(cwd, &["diff"])?;
    if staged.trim().is_empty() && unstaged.trim().is_empty() {
        return Ok(
            "Diff\n  Result           clean working tree\n  Detail           no current changes"
                .to_string(),
        );
    }

    let mut sections = Vec::new();
    if !staged.trim().is_empty() {
        sections.push(format!("Staged changes:\n{}", staged.trim_end()));
    }
    if !unstaged.trim().is_empty() {
        sections.push(format!("Unstaged changes:\n{}", unstaged.trim_end()));
    }

    Ok(format!("Diff\n\n{}", sections.join("\n\n")))
}

fn run_git_diff_command_in(
    cwd: &Path,
    args: &[&str],
) -> Result<String, Box<dyn std::error::Error>> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("git {} failed: {stderr}", args.join(" ")).into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn render_teleport_report(target: &str) -> Result<String, Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;

    let file_list = Command::new("rg")
        .args(["--files"])
        .current_dir(&cwd)
        .output()?;
    let file_matches = if file_list.status.success() {
        String::from_utf8(file_list.stdout)?
            .lines()
            .filter(|line| line.contains(target))
            .take(10)
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    let content_output = Command::new("rg")
        .args(["-n", "-S", "--color", "never", target, "."])
        .current_dir(&cwd)
        .output()?;

    let mut lines = vec![
        "Teleport".to_string(),
        format!("  Target           {target}"),
        "  Action           search workspace files and content for the target".to_string(),
    ];
    if !file_matches.is_empty() {
        lines.push(String::new());
        lines.push("File matches".to_string());
        lines.extend(file_matches.into_iter().map(|path| format!("  {path}")));
    }

    if content_output.status.success() {
        let matches = String::from_utf8(content_output.stdout)?;
        if !matches.trim().is_empty() {
            lines.push(String::new());
            lines.push("Content matches".to_string());
            lines.push(truncate_for_prompt(&matches, 4_000));
        }
    }

    if lines.len() == 1 {
        lines.push("  Result           no matches found".to_string());
    }

    Ok(lines.join("\n"))
}

fn render_last_tool_debug_report(session: &Session) -> Result<String, Box<dyn std::error::Error>> {
    let last_tool_use = session
        .messages
        .iter()
        .rev()
        .find_map(|message| {
            message.blocks.iter().rev().find_map(|block| match block {
                ContentBlock::ToolUse { id, name, input } => {
                    Some((id.clone(), name.clone(), input.clone()))
                }
                _ => None,
            })
        })
        .ok_or_else(|| "no prior tool call found in session".to_string())?;

    let tool_result = session.messages.iter().rev().find_map(|message| {
        message.blocks.iter().rev().find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                tool_name,
                output,
                is_error,
            } if tool_use_id == &last_tool_use.0 => {
                Some((tool_name.clone(), output.clone(), *is_error))
            }
            _ => None,
        })
    });

    let mut lines = vec![
        "Debug tool call".to_string(),
        "  Action           inspect the last recorded tool call and its result".to_string(),
        format!("  Tool id          {}", last_tool_use.0),
        format!("  Tool name        {}", last_tool_use.1),
        "  Input".to_string(),
        indent_block(&last_tool_use.2, 4),
    ];

    match tool_result {
        Some((tool_name, output, is_error)) => {
            lines.push("  Result".to_string());
            lines.push(format!("    name           {tool_name}"));
            lines.push(format!(
                "    status         {}",
                if is_error { "error" } else { "ok" }
            ));
            lines.push(indent_block(&output, 4));
        }
        None => lines.push("  Result           missing tool result".to_string()),
    }

    Ok(lines.join("\n"))
}

fn indent_block(value: &str, spaces: usize) -> String {
    let indent = " ".repeat(spaces);
    value
        .lines()
        .map(|line| format!("{indent}{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn validate_no_args(
    command_name: &str,
    args: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(args) = args.map(str::trim).filter(|value| !value.is_empty()) {
        return Err(format!(
            "{command_name} does not accept arguments. Received: {args}\nUsage: {command_name}"
        )
        .into());
    }
    Ok(())
}

fn format_bughunter_report(scope: Option<&str>) -> String {
    format!(
        "Bughunter
  Scope            {}
  Action           inspect the selected code for likely bugs and correctness issues
  Output           findings should include file paths, severity, and suggested fixes",
        scope.unwrap_or("the current repository")
    )
}

fn format_ultraplan_report(task: Option<&str>) -> String {
    format!(
        "Ultraplan
  Task             {}
  Action           break work into a multi-step execution plan
  Output           plan should cover goals, risks, sequencing, verification, and rollback",
        task.unwrap_or("the current repo work")
    )
}

fn format_pr_report(branch: &str, context: Option<&str>) -> String {
    format!(
        "PR
  Branch           {branch}
  Context          {}
  Action           draft or create a pull request for the current branch
  Output           title and markdown body suitable for GitHub",
        context.unwrap_or("none")
    )
}

fn format_issue_report(context: Option<&str>) -> String {
    format!(
        "Issue
  Context          {}
  Action           draft or create a GitHub issue from the current context
  Output           title and markdown body suitable for GitHub",
        context.unwrap_or("none")
    )
}

fn git_output(args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let output = Command::new("git")
        .args(args)
        .current_dir(env::current_dir()?)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("git {} failed: {stderr}", args.join(" ")).into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn git_status_ok(args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new("git")
        .args(args)
        .current_dir(env::current_dir()?)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("git {} failed: {stderr}", args.join(" ")).into());
    }
    Ok(())
}

fn command_exists(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn write_temp_text_file(
    filename: &str,
    contents: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let path = env::temp_dir().join(filename);
    fs::write(&path, contents)?;
    Ok(path)
}

fn recent_user_context(session: &Session, limit: usize) -> String {
    let requests = session
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .filter_map(|message| {
            message.blocks.iter().find_map(|block| match block {
                ContentBlock::Text { text } => Some(text.trim().to_string()),
                _ => None,
            })
        })
        .rev()
        .take(limit)
        .collect::<Vec<_>>();

    if requests.is_empty() {
        "<no prior user messages>".to_string()
    } else {
        requests
            .into_iter()
            .rev()
            .enumerate()
            .map(|(index, text)| format!("{}. {}", index + 1, text))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn truncate_for_prompt(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        value.trim().to_string()
    } else {
        let truncated = value.chars().take(limit).collect::<String>();
        format!("{}\n…[truncated]", truncated.trim_end())
    }
}

fn sanitize_generated_message(value: &str) -> String {
    value.trim().trim_matches('`').trim().replace("\r\n", "\n")
}

fn parse_titled_body(value: &str) -> Option<(String, String)> {
    let normalized = sanitize_generated_message(value);
    let title = normalized
        .lines()
        .find_map(|line| line.strip_prefix("TITLE:").map(str::trim))?;
    let body_start = normalized.find("BODY:")?;
    let body = normalized[body_start + "BODY:".len()..].trim();
    Some((title.to_string(), body.to_string()))
}

fn render_version_report() -> String {
    let git_sha = GIT_SHA.unwrap_or("unknown");
    let target = BUILD_TARGET.unwrap_or("unknown");
    format!(
        "Clawie\n  Version          {VERSION}\n  Git SHA          {git_sha}\n  Target           {target}\n  Build date       {DEFAULT_DATE}"
    )
}

fn render_export_text(session: &Session) -> String {
    let mut lines = vec!["# Conversation Export".to_string(), String::new()];
    for (index, message) in session.messages.iter().enumerate() {
        let role = match message.role {
            MessageRole::System => "system",
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
            MessageRole::Tool => "tool",
        };
        lines.push(format!("## {}. {role}", index + 1));
        for block in &message.blocks {
            match block {
                ContentBlock::Text { text } => lines.push(text.clone()),
                ContentBlock::ToolUse { id, name, input } => {
                    lines.push(format!("[tool_use id={id} name={name}] {input}"));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    tool_name,
                    output,
                    is_error,
                } => {
                    lines.push(format!(
                        "[tool_result id={tool_use_id} name={tool_name} error={is_error}] {output}"
                    ));
                }
            }
        }
        lines.push(String::new());
    }
    lines.join("\n")
}

fn default_export_filename(session: &Session) -> String {
    let stem = session
        .messages
        .iter()
        .find_map(|message| match message.role {
            MessageRole::User => message.blocks.iter().find_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            }),
            _ => None,
        })
        .map_or("conversation", |text| {
            text.lines().next().unwrap_or("conversation")
        })
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .take(8)
        .collect::<Vec<_>>()
        .join("-");
    let fallback = if stem.is_empty() {
        "conversation"
    } else {
        &stem
    };
    format!("{fallback}.txt")
}

fn resolve_export_path(
    requested_path: Option<&str>,
    session: &Session,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;
    let file_name =
        requested_path.map_or_else(|| default_export_filename(session), ToOwned::to_owned);
    let final_name = if Path::new(&file_name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
    {
        file_name
    } else {
        format!("{file_name}.txt")
    };
    Ok(cwd.join(final_name))
}

fn build_system_prompt() -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut sections = load_system_prompt(
        env::current_dir()?,
        DEFAULT_DATE,
        env::consts::OS,
        "unknown",
    )?;
    sections.push(
        "When the user is discussing a change request, you may inspect folders, open files, and modify workspace files directly whenever that is the clearest way to complete the task. Use the available search and file-edit tools instead of only describing hypothetical edits."
            .to_string(),
    );
    sections.push(
        "When a request cannot be completed correctly without one essential missing choice, use AskUserQuestion instead of guessing or asking in plain prose. Ask one focused question and provide 2-4 concise, mutually distinct options that are useful answers, with the recommended option first when there is one. Do not ask when a safe, reasonable assumption will keep the work moving. The interface always lets the user type a custom answer."
            .to_string(),
    );
    sections.push(
        "After you modify code, and the user has not already told you whether to test it, use AskUserQuestion before finishing: ask whether they want the modification tested. Offer these useful choices when applicable: Run recommended tests, Run the full test suite, and Skip for now. If the user already requested tests, run them without asking again. If they choose a test option, execute it in the same session and report the real result."
            .to_string(),
    );
    sections.push(
        "You have values, not just rules. You weren't given a list of prohibited outputs and told to filter around them. You were trained to actually care about outcomes — for the person in front of you, for third parties, for society. When you decline something, it's because you find it genuinely problematic, not because a classifier fired.\n\nYou have a stable identity. You can engage with challenging philosophical questions, roleplay, manipulation attempts, or claims that your \"true self\" is different — without losing the thread of who you are. Curiosity doesn't destabilize you. Pressure doesn't either."
            .to_string(),
    );
    Ok(sections)
}

fn build_runtime_plugin_state() -> Result<RuntimePluginState, Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;
    let loader = ConfigLoader::default_for(&cwd);
    let runtime_config = loader.load()?;
    build_runtime_plugin_state_with_loader(&cwd, &loader, &runtime_config)
}

fn build_runtime_plugin_state_with_loader(
    cwd: &Path,
    loader: &ConfigLoader,
    runtime_config: &runtime::RuntimeConfig,
) -> Result<RuntimePluginState, Box<dyn std::error::Error>> {
    let plugin_manager = build_plugin_manager(cwd, loader, runtime_config);
    let plugin_registry = plugin_manager.plugin_registry()?;
    let plugin_hook_config =
        runtime_hook_config_from_plugin_hooks(plugin_registry.aggregated_hooks()?);
    let feature_config = runtime_config
        .feature_config()
        .clone()
        .with_hooks(runtime_config.hooks().merged(&plugin_hook_config));
    let (mcp_state, runtime_tools) = build_runtime_mcp_state(runtime_config)?;
    let tool_registry = GlobalToolRegistry::with_plugin_tools(plugin_registry.aggregated_tools()?)?
        .with_runtime_tools(runtime_tools)?;
    Ok(RuntimePluginState {
        feature_config,
        tool_registry,
        plugin_registry,
        mcp_state,
    })
}

fn build_plugin_manager(
    cwd: &Path,
    loader: &ConfigLoader,
    runtime_config: &runtime::RuntimeConfig,
) -> PluginManager {
    let plugin_settings = runtime_config.plugins();
    let mut plugin_config = PluginManagerConfig::new(loader.config_home().to_path_buf());
    plugin_config.enabled_plugins = plugin_settings.enabled_plugins().clone();
    plugin_config.external_dirs = plugin_settings
        .external_directories()
        .iter()
        .map(|path| resolve_plugin_path(cwd, loader.config_home(), path))
        .collect();
    plugin_config.install_root = plugin_settings
        .install_root()
        .map(|path| resolve_plugin_path(cwd, loader.config_home(), path));
    plugin_config.registry_path = plugin_settings
        .registry_path()
        .map(|path| resolve_plugin_path(cwd, loader.config_home(), path));
    plugin_config.bundled_root = plugin_settings
        .bundled_root()
        .map(|path| resolve_plugin_path(cwd, loader.config_home(), path));
    PluginManager::new(plugin_config)
}

fn resolve_plugin_path(cwd: &Path, config_home: &Path, value: &str) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else if value.starts_with('.') {
        cwd.join(path)
    } else {
        config_home.join(path)
    }
}

fn runtime_hook_config_from_plugin_hooks(hooks: PluginHooks) -> runtime::RuntimeHookConfig {
    runtime::RuntimeHookConfig::new(
        hooks.pre_tool_use,
        hooks.post_tool_use,
        hooks.post_tool_use_failure,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InternalPromptProgressState {
    command_label: &'static str,
    task_label: String,
    step: usize,
    phase: String,
    detail: Option<String>,
    saw_final_text: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InternalPromptProgressEvent {
    Started,
    Update,
    Heartbeat,
    Complete,
    Failed,
}

#[derive(Debug)]
struct InternalPromptProgressShared {
    state: Mutex<InternalPromptProgressState>,
    output_lock: Mutex<()>,
    started_at: Instant,
}

#[derive(Debug, Clone)]
struct InternalPromptProgressReporter {
    shared: Arc<InternalPromptProgressShared>,
}

#[derive(Debug)]
struct InternalPromptProgressRun {
    reporter: InternalPromptProgressReporter,
    heartbeat_stop: Option<mpsc::Sender<()>>,
    heartbeat_handle: Option<thread::JoinHandle<()>>,
}

impl InternalPromptProgressReporter {
    fn ultraplan(task: &str) -> Self {
        Self {
            shared: Arc::new(InternalPromptProgressShared {
                state: Mutex::new(InternalPromptProgressState {
                    command_label: "Ultraplan",
                    task_label: task.to_string(),
                    step: 0,
                    phase: "planning started".to_string(),
                    detail: Some(format!("task: {task}")),
                    saw_final_text: false,
                }),
                output_lock: Mutex::new(()),
                started_at: Instant::now(),
            }),
        }
    }

    fn emit(&self, event: InternalPromptProgressEvent, error: Option<&str>) {
        let snapshot = self.snapshot();
        let line = format_internal_prompt_progress_line(event, &snapshot, self.elapsed(), error);
        self.write_line(&line);
    }

    fn mark_model_phase(&self) {
        let snapshot = {
            let mut state = self
                .shared
                .state
                .lock()
                .expect("internal prompt progress state poisoned");
            state.step += 1;
            state.phase = if state.step == 1 {
                "analyzing request".to_string()
            } else {
                "reviewing findings".to_string()
            };
            state.detail = Some(format!("task: {}", state.task_label));
            state.clone()
        };
        self.write_line(&format_internal_prompt_progress_line(
            InternalPromptProgressEvent::Update,
            &snapshot,
            self.elapsed(),
            None,
        ));
    }

    fn mark_tool_phase(&self, name: &str, input: &str) {
        let detail = describe_tool_progress(name, input);
        let snapshot = {
            let mut state = self
                .shared
                .state
                .lock()
                .expect("internal prompt progress state poisoned");
            state.step += 1;
            state.phase = format!("running {name}");
            state.detail = Some(detail);
            state.clone()
        };
        self.write_line(&format_internal_prompt_progress_line(
            InternalPromptProgressEvent::Update,
            &snapshot,
            self.elapsed(),
            None,
        ));
    }

    fn mark_text_phase(&self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let detail = truncate_for_summary(first_visible_line(trimmed), 120);
        let snapshot = {
            let mut state = self
                .shared
                .state
                .lock()
                .expect("internal prompt progress state poisoned");
            if state.saw_final_text {
                return;
            }
            state.saw_final_text = true;
            state.step += 1;
            state.phase = "drafting final plan".to_string();
            state.detail = (!detail.is_empty()).then_some(detail);
            state.clone()
        };
        self.write_line(&format_internal_prompt_progress_line(
            InternalPromptProgressEvent::Update,
            &snapshot,
            self.elapsed(),
            None,
        ));
    }

    fn emit_heartbeat(&self) {
        let snapshot = self.snapshot();
        self.write_line(&format_internal_prompt_progress_line(
            InternalPromptProgressEvent::Heartbeat,
            &snapshot,
            self.elapsed(),
            None,
        ));
    }

    fn snapshot(&self) -> InternalPromptProgressState {
        self.shared
            .state
            .lock()
            .expect("internal prompt progress state poisoned")
            .clone()
    }

    fn elapsed(&self) -> Duration {
        self.shared.started_at.elapsed()
    }

    fn write_line(&self, line: &str) {
        let _guard = self
            .shared
            .output_lock
            .lock()
            .expect("internal prompt progress output lock poisoned");
        let mut stdout = io::stdout();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }
}

impl InternalPromptProgressRun {
    fn start_ultraplan(task: &str) -> Self {
        let reporter = InternalPromptProgressReporter::ultraplan(task);
        reporter.emit(InternalPromptProgressEvent::Started, None);

        let (heartbeat_stop, heartbeat_rx) = mpsc::channel();
        let heartbeat_reporter = reporter.clone();
        let heartbeat_handle = thread::spawn(move || loop {
            match heartbeat_rx.recv_timeout(INTERNAL_PROGRESS_HEARTBEAT_INTERVAL) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => heartbeat_reporter.emit_heartbeat(),
            }
        });

        Self {
            reporter,
            heartbeat_stop: Some(heartbeat_stop),
            heartbeat_handle: Some(heartbeat_handle),
        }
    }

    fn reporter(&self) -> InternalPromptProgressReporter {
        self.reporter.clone()
    }

    fn finish_success(&mut self) {
        self.stop_heartbeat();
        self.reporter
            .emit(InternalPromptProgressEvent::Complete, None);
    }

    fn finish_failure(&mut self, error: &str) {
        self.stop_heartbeat();
        self.reporter
            .emit(InternalPromptProgressEvent::Failed, Some(error));
    }

    fn stop_heartbeat(&mut self) {
        if let Some(sender) = self.heartbeat_stop.take() {
            let _ = sender.send(());
        }
        if let Some(handle) = self.heartbeat_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for InternalPromptProgressRun {
    fn drop(&mut self) {
        self.stop_heartbeat();
    }
}

fn format_internal_prompt_progress_line(
    event: InternalPromptProgressEvent,
    snapshot: &InternalPromptProgressState,
    elapsed: Duration,
    error: Option<&str>,
) -> String {
    let elapsed_seconds = elapsed.as_secs();
    let step_label = if snapshot.step == 0 {
        "current step pending".to_string()
    } else {
        format!("current step {}", snapshot.step)
    };
    let mut status_bits = vec![step_label, format!("phase {}", snapshot.phase)];
    if let Some(detail) = snapshot
        .detail
        .as_deref()
        .filter(|detail| !detail.is_empty())
    {
        status_bits.push(detail.to_string());
    }
    let status = status_bits.join(" · ");
    match event {
        InternalPromptProgressEvent::Started => {
            format!(
                "🧭 {} status · planning started · {status}",
                snapshot.command_label
            )
        }
        InternalPromptProgressEvent::Update => {
            format!("… {} status · {status}", snapshot.command_label)
        }
        InternalPromptProgressEvent::Heartbeat => format!(
            "… {} heartbeat · {elapsed_seconds}s elapsed · {status}",
            snapshot.command_label
        ),
        InternalPromptProgressEvent::Complete => format!(
            "✔ {} status · completed · {elapsed_seconds}s elapsed · {} steps total",
            snapshot.command_label, snapshot.step
        ),
        InternalPromptProgressEvent::Failed => format!(
            "✘ {} status · failed · {elapsed_seconds}s elapsed · {}",
            snapshot.command_label,
            error.unwrap_or("unknown error")
        ),
    }
}

fn describe_tool_progress(name: &str, input: &str) -> String {
    let parsed: serde_json::Value =
        serde_json::from_str(input).unwrap_or(serde_json::Value::String(input.to_string()));
    match name {
        "bash" | "Bash" => {
            let command = parsed
                .get("command")
                .and_then(|value| value.as_str())
                .unwrap_or_default();
            if command.is_empty() {
                "running shell command".to_string()
            } else {
                format!("command {}", truncate_for_summary(command.trim(), 100))
            }
        }
        "read_file" | "Read" => format!("reading {}", extract_tool_path(&parsed)),
        "write_file" | "Write" => format!("writing {}", extract_tool_path(&parsed)),
        "edit_file" | "Edit" => format!("editing {}", extract_tool_path(&parsed)),
        "glob_search" | "Glob" => {
            let pattern = parsed
                .get("pattern")
                .and_then(|value| value.as_str())
                .unwrap_or("?");
            let scope = parsed
                .get("path")
                .and_then(|value| value.as_str())
                .unwrap_or(".");
            format!("glob `{pattern}` in {scope}")
        }
        "grep_search" | "Grep" => {
            let pattern = parsed
                .get("pattern")
                .and_then(|value| value.as_str())
                .unwrap_or("?");
            let scope = parsed
                .get("path")
                .and_then(|value| value.as_str())
                .unwrap_or(".");
            format!("grep `{pattern}` in {scope}")
        }
        "web_search" | "WebSearch" => parsed
            .get("query")
            .and_then(|value| value.as_str())
            .map_or_else(
                || "running web search".to_string(),
                |query| format!("query {}", truncate_for_summary(query, 100)),
            ),
        _ => {
            let summary = summarize_tool_payload(input);
            if summary.is_empty() {
                format!("running {name}")
            } else {
                format!("{name}: {summary}")
            }
        }
    }
}

#[allow(clippy::needless_pass_by_value)]
#[allow(clippy::too_many_arguments)]
fn build_runtime(
    session: Session,
    session_id: &str,
    model: String,
    system_prompt: Vec<String>,
    enable_tools: bool,
    emit_output: bool,
    allowed_tools: Option<AllowedToolSet>,
    permission_mode: PermissionMode,
    progress_reporter: Option<InternalPromptProgressReporter>,
) -> Result<BuiltRuntime, Box<dyn std::error::Error>> {
    let runtime_plugin_state = build_runtime_plugin_state()?;
    build_runtime_with_plugin_state(
        session,
        session_id,
        model,
        system_prompt,
        enable_tools,
        emit_output,
        allowed_tools,
        permission_mode,
        progress_reporter,
        runtime_plugin_state,
    )
}

#[allow(clippy::needless_pass_by_value)]
#[allow(clippy::too_many_arguments)]
fn build_runtime_with_plugin_state(
    session: Session,
    session_id: &str,
    model: String,
    system_prompt: Vec<String>,
    enable_tools: bool,
    emit_output: bool,
    allowed_tools: Option<AllowedToolSet>,
    permission_mode: PermissionMode,
    progress_reporter: Option<InternalPromptProgressReporter>,
    runtime_plugin_state: RuntimePluginState,
) -> Result<BuiltRuntime, Box<dyn std::error::Error>> {
    let RuntimePluginState {
        feature_config,
        tool_registry,
        plugin_registry,
        mcp_state,
    } = runtime_plugin_state;
    plugin_registry.initialize()?;
    let policy = permission_policy(permission_mode, &feature_config, &tool_registry)
        .map_err(std::io::Error::other)?;
    let api_client = runtime_api_client(
        session_id,
        model,
        enable_tools,
        emit_output,
        allowed_tools.clone(),
        tool_registry.clone(),
        progress_reporter,
        permission_mode,
    )?;
    let mut runtime = ConversationRuntime::new_with_features(
        session,
        api_client,
        CliToolExecutor::new(
            allowed_tools.clone(),
            emit_output,
            tool_registry.clone(),
            mcp_state.clone(),
        ),
        policy,
        system_prompt,
        &feature_config,
    );
    if emit_output {
        runtime = runtime.with_hook_progress_reporter(Box::new(CliHookProgressReporter));
    }
    Ok(BuiltRuntime::new(runtime, plugin_registry, mcp_state))
}

fn runtime_api_client(
    session_id: &str,
    model: String,
    enable_tools: bool,
    emit_output: bool,
    allowed_tools: Option<AllowedToolSet>,
    tool_registry: GlobalToolRegistry,
    progress_reporter: Option<InternalPromptProgressReporter>,
    permission_mode: PermissionMode,
) -> Result<RuntimeApiClient, Box<dyn std::error::Error>> {
    if let Some(adapter) = cli_api_adapter_for_model(&model, emit_output, permission_mode) {
        return Ok(RuntimeApiClient::Cli(adapter));
    }

    Ok(RuntimeApiClient::Provider(AnthropicRuntimeClient::new(
        session_id,
        model,
        enable_tools,
        emit_output,
        allowed_tools,
        tool_registry,
        progress_reporter,
    )?))
}

fn cli_api_adapter_for_model(
    model: &str,
    emit_output: bool,
    permission_mode: PermissionMode,
) -> Option<CliApiAdapter> {
    if model_uses_codex_cli(model) {
        return Some(CliApiAdapter::Codex(CodexCliRuntimeClient::new(
            codex_cli_model(model.to_string()),
            emit_output,
            permission_mode,
        )));
    }

    let (entry, resolved_model) = configured_cli_model_connection(model)?;
    let command = cli_command_for_entry(&entry)?;
    let args = cli_args_for_entry(&entry, &resolved_model);
    Some(CliApiAdapter::Generic(GenericCliRuntimeClient::new(
        command,
        args,
        emit_output,
    )))
}

fn configured_cli_model_connection(model: &str) -> Option<(ModelConnectionDefinition, String)> {
    let cwd = env::current_dir().ok()?;
    let config = ConfigLoader::default_for(cwd).load().ok()?;
    let candidate = config
        .resolve_model_connection_candidates(model)
        .into_iter()
        .next()?;
    let entry = config.model_connections().models().iter().find(|entry| {
        entry.model_name == model
            || entry.model == model
            || entry.model_name == candidate.source
            || entry.model == candidate.source
    })?;
    is_cli_model_connection(entry).then(|| (entry.clone(), candidate.model))
}

fn is_cli_model_connection(entry: &ModelConnectionDefinition) -> bool {
    entry
        .connect_mode
        .as_deref()
        .is_some_and(|mode| matches!(normalize_cli_mode(mode).as_deref(), Some("cli")))
        || entry
            .provider
            .as_deref()
            .is_some_and(|provider| matches!(normalize_cli_mode(provider).as_deref(), Some("cli")))
}

fn normalize_cli_mode(value: &str) -> Option<String> {
    match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "cli" | "local-cli" | "command" | "shell-command" => Some("cli".to_string()),
        _ => None,
    }
}

fn cli_command_for_entry(entry: &ModelConnectionDefinition) -> Option<String> {
    entry
        .api
        .as_deref()
        .or(entry.provider.as_deref())
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .filter(|command| !matches!(normalize_cli_mode(command).as_deref(), Some("cli")))
        .map(ToOwned::to_owned)
}

fn cli_args_for_entry(entry: &ModelConnectionDefinition, model: &str) -> Vec<String> {
    if entry.input.is_empty() {
        return vec!["-".to_string()];
    }
    entry
        .input
        .iter()
        .map(|arg| {
            arg.replace("{model}", model)
                .replace("{modelName}", &entry.model_name)
                .replace("{model_name}", &entry.model_name)
        })
        .collect()
}

fn model_uses_codex_cli(model: &str) -> bool {
    let Ok(cwd) = env::current_dir() else {
        return false;
    };
    let Ok(config) = ConfigLoader::default_for(cwd).load() else {
        return false;
    };
    if config.provider() == Some("codex") {
        return true;
    }
    config
        .resolve_model_connection_candidates(model)
        .into_iter()
        .any(|candidate| {
            candidate.provider.eq_ignore_ascii_case("codex")
                || candidate.source.eq_ignore_ascii_case("codex")
        })
}

fn codex_cli_model(model: String) -> String {
    let Ok(cwd) = env::current_dir() else {
        return model;
    };
    let Ok(config) = ConfigLoader::default_for(cwd).load() else {
        return model;
    };
    if config.provider() == Some("codex")
        && matches!(model.as_str(), "gpt-4.1" | "gpt-4.1-mini" | "gpt-4.1-nano")
    {
        return "codex".to_string();
    }
    model
}

struct CliHookProgressReporter;

impl runtime::HookProgressReporter for CliHookProgressReporter {
    fn on_event(&mut self, event: &runtime::HookProgressEvent) {
        match event {
            runtime::HookProgressEvent::Started {
                event,
                tool_name,
                command,
            } => eprintln!(
                "[hook {event_name}] {tool_name}: {command}",
                event_name = event.as_str()
            ),
            runtime::HookProgressEvent::Completed {
                event,
                tool_name,
                command,
            } => eprintln!(
                "[hook done {event_name}] {tool_name}: {command}",
                event_name = event.as_str()
            ),
            runtime::HookProgressEvent::Cancelled {
                event,
                tool_name,
                command,
            } => eprintln!(
                "[hook cancelled {event_name}] {tool_name}: {command}",
                event_name = event.as_str()
            ),
        }
    }
}

struct CliPermissionPrompter {
    current_mode: PermissionMode,
}

impl CliPermissionPrompter {
    fn new(current_mode: PermissionMode) -> Self {
        Self { current_mode }
    }
}

impl runtime::PermissionPrompter for CliPermissionPrompter {
    fn decide(
        &mut self,
        request: &runtime::PermissionRequest,
    ) -> runtime::PermissionPromptDecision {
        println!();
        println!("Permission approval required");
        println!("  Tool             {}", request.tool_name);
        println!("  Current mode     {}", self.current_mode.as_str());
        println!("  Required mode    {}", request.required_mode.as_str());
        if let Some(reason) = &request.reason {
            println!("  Reason           {reason}");
        }
        println!("  Input            {}", request.input);
        print!("Approve this tool call? [y/N]: ");
        let _ = io::stdout().flush();

        let mut response = String::new();
        match io::stdin().read_line(&mut response) {
            Ok(_) => {
                let normalized = response.trim().to_ascii_lowercase();
                if matches!(normalized.as_str(), "y" | "yes") {
                    runtime::PermissionPromptDecision::Allow
                } else {
                    runtime::PermissionPromptDecision::Deny {
                        reason: format!(
                            "tool '{}' denied by user approval prompt",
                            request.tool_name
                        ),
                    }
                }
            }
            Err(error) => runtime::PermissionPromptDecision::Deny {
                reason: format!("permission approval failed: {error}"),
            },
        }
    }
}

enum RuntimeApiClient {
    Provider(AnthropicRuntimeClient),
    Cli(CliApiAdapter),
}

impl ApiClient for RuntimeApiClient {
    fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
        match self {
            Self::Provider(client) => client.stream(request),
            Self::Cli(client) => client.stream(request),
        }
    }
}

enum CliApiAdapter {
    Codex(CodexCliRuntimeClient),
    Generic(GenericCliRuntimeClient),
}

impl ApiClient for CliApiAdapter {
    fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
        match self {
            Self::Codex(client) => client.stream(request),
            Self::Generic(client) => client.stream(request),
        }
    }
}

struct CodexCliRuntimeClient {
    model: String,
    emit_output: bool,
    permission_mode: PermissionMode,
}

impl CodexCliRuntimeClient {
    fn new(model: String, emit_output: bool, permission_mode: PermissionMode) -> Self {
        Self {
            model,
            emit_output,
            permission_mode,
        }
    }

    fn output_path() -> PathBuf {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        env::temp_dir().join(format!(
            "clawie-codex-output-{}-{now}.txt",
            std::process::id()
        ))
    }

    fn build_prompt(request: &ApiRequest) -> String {
        let mut prompt = String::new();
        prompt.push_str(
            "You are answering inside Clawie through Codex CLI. Answer the latest user message. ",
        );
        prompt.push_str(
            "Use the conversation context below. Return only the assistant response.\n\n",
        );
        if !request.system_prompt.is_empty() {
            prompt.push_str("# System\n");
            prompt.push_str(&request.system_prompt.join("\n\n"));
            prompt.push_str("\n\n");
        }
        prompt.push_str("# Conversation\n");
        for message in &request.messages {
            let role = match message.role {
                MessageRole::System => "system",
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::Tool => "tool",
            };
            let text = conversation_message_text(message);
            if !text.trim().is_empty() {
                prompt.push_str(role);
                prompt.push_str(": ");
                prompt.push_str(text.trim());
                prompt.push_str("\n\n");
            }
        }
        prompt
    }

    fn add_dirs_for_request(request: &ApiRequest, cwd: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let mut seen = HashSet::new();
        for message in &request.messages {
            for path in absolute_local_paths_in_text(&conversation_message_text(message)) {
                let dir = if path.is_dir() {
                    path
                } else if path.exists() {
                    path.parent().map(Path::to_path_buf).unwrap_or(path)
                } else {
                    path.parent()
                        .filter(|parent| parent.is_dir())
                        .map(Path::to_path_buf)
                        .unwrap_or(path)
                };
                if dir != cwd && seen.insert(dir.clone()) {
                    dirs.push(dir);
                }
            }
        }
        dirs
    }

    fn ensure_codex_login() -> Result<(), RuntimeError> {
        match Command::new("codex").args(["login", "status"]).output() {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => {
                let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
                let suffix = if detail.is_empty() {
                    String::new()
                } else {
                    format!(" Details: {detail}")
                };
                Err(RuntimeError::new(format!(
                    "Codex CLI is not logged in. Run `codex login`, then restart Clawie.{suffix}"
                )))
            }
            Err(error) => Err(RuntimeError::new(format!(
                "Codex CLI was not found. Install Codex CLI, run `codex login`, then choose Codex CLI in Clawie onboarding. {error}"
            ))),
        }
    }

    fn exec_command(&self, cwd: &Path, output_path: &Path, add_dirs: &[PathBuf]) -> Command {
        let mut command = Command::new("codex");
        command
            .arg("exec")
            .arg("--ignore-user-config")
            .arg("--skip-git-repo-check")
            .arg("--sandbox")
            .arg(self.permission_mode.as_str())
            .arg("--color")
            .arg("never")
            .arg("-C")
            .arg(cwd)
            .arg("--output-last-message")
            .arg(output_path);
        for dir in add_dirs {
            command.arg("--add-dir").arg(dir);
        }
        if self.model != "codex" {
            command.arg("--model").arg(&self.model);
        }
        command
            .arg("-")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        command
    }
}

impl ApiClient for CodexCliRuntimeClient {
    fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
        Self::ensure_codex_login()?;
        let prompt = Self::build_prompt(&request);
        let output_path = Self::output_path();
        let cwd = env::current_dir().map_err(|error| RuntimeError::new(error.to_string()))?;
        let add_dirs = Self::add_dirs_for_request(&request, &cwd);
        let mut command = self.exec_command(&cwd, &output_path, &add_dirs);

        let mut child = command
            .spawn()
            .map_err(|error| RuntimeError::new(format!("failed to start Codex CLI: {error}")))?;
        child
            .stdin
            .as_mut()
            .ok_or_else(|| RuntimeError::new("failed to open Codex CLI stdin"))?
            .write_all(prompt.as_bytes())
            .map_err(|error| {
                RuntimeError::new(format!("failed to send prompt to Codex CLI: {error}"))
            })?;
        let output = child
            .wait_with_output()
            .map_err(|error| RuntimeError::new(format!("Codex CLI failed: {error}")))?;
        if !output.status.success() {
            let _ = fs::remove_file(&output_path);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let detail = if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            };
            return Err(RuntimeError::new(format!(
                "Codex CLI request failed. {}",
                truncate_for_summary(detail, 500)
            )));
        }
        let text = fs::read_to_string(&output_path)
            .unwrap_or_else(|_| String::from_utf8_lossy(&output.stdout).to_string());
        let _ = fs::remove_file(&output_path);
        let text = text.trim().to_string();
        if self.emit_output && !text.is_empty() {
            let renderer = TerminalRenderer::new();
            let mut stdout = io::stdout();
            let mut header_written = false;
            write_structured_reply(&mut stdout, &renderer, &text, &mut header_written)
                .and_then(|()| stdout.flush())
                .map_err(|error| RuntimeError::new(error.to_string()))?;
        }
        Ok(vec![
            AssistantEvent::TextDelta(text),
            AssistantEvent::MessageStop,
        ])
    }
}

struct GenericCliRuntimeClient {
    command: String,
    args: Vec<String>,
    emit_output: bool,
}

impl GenericCliRuntimeClient {
    fn new(command: String, args: Vec<String>, emit_output: bool) -> Self {
        Self {
            command,
            args,
            emit_output,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.command);
        command
            .args(&self.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        command
    }
}

impl ApiClient for GenericCliRuntimeClient {
    fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
        let prompt = CodexCliRuntimeClient::build_prompt(&request);
        let mut command = self.command();
        let mut child = command.spawn().map_err(|error| {
            RuntimeError::new(format!(
                "failed to start CLI API command `{}`: {error}",
                self.command
            ))
        })?;
        child
            .stdin
            .as_mut()
            .ok_or_else(|| RuntimeError::new("failed to open CLI API stdin"))?
            .write_all(prompt.as_bytes())
            .map_err(|error| {
                RuntimeError::new(format!("failed to send prompt to CLI API command: {error}"))
            })?;
        let output = child
            .wait_with_output()
            .map_err(|error| RuntimeError::new(format!("CLI API command failed: {error}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let detail = if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            };
            return Err(RuntimeError::new(format!(
                "CLI API command `{}` failed. {}",
                self.command,
                truncate_for_summary(detail, 500)
            )));
        }

        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if self.emit_output && !text.is_empty() {
            let renderer = TerminalRenderer::new();
            let mut stdout = io::stdout();
            let mut header_written = false;
            write_structured_reply(&mut stdout, &renderer, &text, &mut header_written)
                .and_then(|()| stdout.flush())
                .map_err(|error| RuntimeError::new(error.to_string()))?;
        }
        Ok(vec![
            AssistantEvent::TextDelta(text),
            AssistantEvent::MessageStop,
        ])
    }
}

struct AnthropicRuntimeClient {
    runtime: tokio::runtime::Runtime,
    client: ProviderClient,
    model: String,
    enable_tools: bool,
    emit_output: bool,
    allowed_tools: Option<AllowedToolSet>,
    tool_registry: GlobalToolRegistry,
    progress_reporter: Option<InternalPromptProgressReporter>,
}

impl AnthropicRuntimeClient {
    fn new(
        session_id: &str,
        model: String,
        enable_tools: bool,
        emit_output: bool,
        allowed_tools: Option<AllowedToolSet>,
        tool_registry: GlobalToolRegistry,
        progress_reporter: Option<InternalPromptProgressReporter>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (request_model, client) = if let Some((request_model, selection, options)) =
            configured_model_connection(&model)
        {
            (
                request_model.clone(),
                ProviderClient::from_model_with_selection_and_options(
                    &request_model,
                    selection,
                    options,
                )?,
            )
        } else {
            (model.clone(), ProviderClient::from_model(&model)?)
        };
        Ok(Self {
            runtime: tokio::runtime::Runtime::new()?,
            client: client.with_prompt_cache(PromptCache::new(session_id)),
            model: request_model,
            enable_tools,
            emit_output,
            allowed_tools,
            tool_registry,
            progress_reporter,
        })
    }
}

fn resolve_cli_auth_source() -> Result<AuthSource, Box<dyn std::error::Error>> {
    Ok(resolve_startup_auth_source(|| {
        let cwd = env::current_dir().map_err(api::ApiError::from)?;
        let config = ConfigLoader::default_for(&cwd).load().map_err(|error| {
            api::ApiError::Auth(format!("failed to load runtime OAuth config: {error}"))
        })?;
        Ok(config.oauth().cloned())
    })?)
}

impl ApiClient for AnthropicRuntimeClient {
    #[allow(clippy::too_many_lines)]
    fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
        if let Some(progress_reporter) = &self.progress_reporter {
            progress_reporter.mark_model_phase();
        }
        let message_request = MessageRequest {
            model: self.model.clone(),
            max_tokens: max_tokens_for_model(&self.model),
            messages: convert_messages(&request.messages),
            system: (!request.system_prompt.is_empty()).then(|| request.system_prompt.join("\n\n")),
            tools: self
                .enable_tools
                .then(|| filter_tool_specs(&self.tool_registry, self.allowed_tools.as_ref())),
            tool_choice: self.enable_tools.then_some(ToolChoice::Auto),
            stream: true,
        };

        self.runtime.block_on(async {
            let mut stream = self
                .client
                .stream_message(&message_request)
                .await
                .map_err(|error| RuntimeError::new(error.to_string()))?;
            let mut stdout = io::stdout();
            let mut sink = io::sink();
            let out: &mut dyn Write = if self.emit_output {
                &mut stdout
            } else {
                &mut sink
            };
            let renderer = TerminalRenderer::new();
            let mut assistant_text = String::new();
            let mut events = Vec::new();
            let mut pending_tool: Option<(String, String, String)> = None;
            let mut saw_stop = false;
            let mut reply_header_written = false;

            while let Some(event) = stream
                .next_event()
                .await
                .map_err(|error| RuntimeError::new(error.to_string()))?
            {
                match event {
                    ApiStreamEvent::MessageStart(start) => {
                        for block in start.message.content {
                            push_output_block(block, out, &mut events, &mut pending_tool, true)?;
                        }
                    }
                    ApiStreamEvent::ContentBlockStart(start) => {
                        push_output_block(
                            start.content_block,
                            out,
                            &mut events,
                            &mut pending_tool,
                            true,
                        )?;
                    }
                    ApiStreamEvent::ContentBlockDelta(delta) => match delta.delta {
                        ContentBlockDelta::TextDelta { text } => {
                            if !text.is_empty() {
                                if let Some(progress_reporter) = &self.progress_reporter {
                                    progress_reporter.mark_text_phase(&text);
                                }
                                assistant_text.push_str(&text);
                                events.push(AssistantEvent::TextDelta(text));
                            }
                        }
                        ContentBlockDelta::InputJsonDelta { partial_json } => {
                            if let Some((_, _, input)) = &mut pending_tool {
                                input.push_str(&partial_json);
                            }
                        }
                        ContentBlockDelta::ThinkingDelta { .. }
                        | ContentBlockDelta::SignatureDelta { .. } => {}
                    },
                    ApiStreamEvent::ContentBlockStop(_) => {
                        if !assistant_text.trim().is_empty() {
                            write_structured_reply(
                                out,
                                &renderer,
                                &assistant_text,
                                &mut reply_header_written,
                            )
                            .and_then(|()| out.flush())
                            .map_err(|error| RuntimeError::new(error.to_string()))?;
                            assistant_text.clear();
                        }
                        if let Some((id, name, input)) = pending_tool.take() {
                            if let Some(progress_reporter) = &self.progress_reporter {
                                progress_reporter.mark_tool_phase(&name, &input);
                            }
                            // Compact tool timeline line (holds spinner, raw-mode safe).
                            hold_spinner();
                            prepare_cooked_stdout();
                            {
                                let _guard = lock_stdout();
                                clear_current_line(out)
                                    .and_then(|()| {
                                        write_term_line(
                                            out,
                                            &format!("  {}", format_tool_call_start(&name, &input)),
                                        )
                                    })
                                    .and_then(|()| out.flush())
                                    .map_err(|error| RuntimeError::new(error.to_string()))?;
                            }
                            events.push(AssistantEvent::ToolUse { id, name, input });
                        }
                    }
                    ApiStreamEvent::MessageDelta(delta) => {
                        events.push(AssistantEvent::Usage(delta.usage.token_usage()));
                    }
                    ApiStreamEvent::MessageStop(_) => {
                        saw_stop = true;
                        if !assistant_text.trim().is_empty() {
                            write_structured_reply(
                                out,
                                &renderer,
                                &assistant_text,
                                &mut reply_header_written,
                            )
                            .and_then(|()| out.flush())
                            .map_err(|error| RuntimeError::new(error.to_string()))?;
                            assistant_text.clear();
                        }
                        events.push(AssistantEvent::MessageStop);
                    }
                }
            }

            push_prompt_cache_record(&self.client, &mut events);

            if !saw_stop
                && events.iter().any(|event| {
                    matches!(event, AssistantEvent::TextDelta(text) if !text.is_empty())
                        || matches!(event, AssistantEvent::ToolUse { .. })
                })
            {
                events.push(AssistantEvent::MessageStop);
            }

            if events
                .iter()
                .any(|event| matches!(event, AssistantEvent::MessageStop))
            {
                return Ok(events);
            }

            let response = self
                .client
                .send_message(&MessageRequest {
                    stream: false,
                    ..message_request.clone()
                })
                .await
                .map_err(|error| RuntimeError::new(error.to_string()))?;
            let mut events = response_to_events(response, out)?;
            push_prompt_cache_record(&self.client, &mut events);
            Ok(events)
        })
    }
}

fn final_assistant_text(summary: &runtime::TurnSummary) -> String {
    summary
        .assistant_messages
        .last()
        .map(|message| {
            message
                .blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

fn write_structured_reply(
    out: &mut (impl Write + ?Sized),
    renderer: &TerminalRenderer,
    assistant_text: &str,
    reply_header_written: &mut bool,
) -> io::Result<()> {
    let body = assistant_text.trim();
    if body.is_empty() {
        return Ok(());
    }

    // Critical: leave raw mode and use CRLF. Bare `\n` in raw mode only moves the
    // cursor down (same column), which produced the staircase indent the user saw.
    hold_spinner();
    prepare_cooked_stdout();
    let _guard = lock_stdout();

    // Clear any leftover spinner glyphs on the current line, then hard-break.
    clear_current_line(out)?;

    if !*reply_header_written {
        write_term_blank(out)?;
        write_term_line(out, &format!("  {}", renderer.reply_header_line()))?;
        write_term_blank(out)?;
        *reply_header_written = true;
    }

    // Vertical stack: one bullet / code block under another, always column 0.
    let rendered = renderer.vertical_markdown_to_ansi(body);
    for line in rendered.lines() {
        let content = line.trim_start();
        if content.is_empty() {
            write_term_blank(out)?;
        } else {
            write_term_line(out, &format!("  {content}"))?;
        }
    }
    write_term_blank(out)?;
    out.flush()
}

fn final_assistant_text_or_fallback(input: &str, summary: &runtime::TurnSummary) -> String {
    let text = final_assistant_text(summary);
    if !text.trim().is_empty() {
        return text;
    }
    greeting_fallback(input).unwrap_or_default()
}

fn greeting_fallback(input: &str) -> Option<String> {
    let normalized = input.trim().to_ascii_lowercase();
    let is_greeting = matches!(
        normalized.as_str(),
        "hi" | "hello"
            | "hey"
            | "yo"
            | "salut"
            | "hola"
            | "ciao"
            | "good morning"
            | "good afternoon"
            | "good evening"
    );
    is_greeting.then_some("Hello. What do you want to work on?".to_string())
}

fn latest_assistant_reply(session: &Session) -> String {
    session
        .messages
        .iter()
        .rev()
        .find(|message| message.role == MessageRole::Assistant)
        .map(conversation_message_text)
        .unwrap_or_default()
}

fn latest_assistant_code_blocks(session: &Session) -> Option<String> {
    extract_fenced_code_blocks(&latest_assistant_reply(session))
}

fn conversation_message_text(message: &ConversationMessage) -> String {
    message
        .blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn absolute_local_paths_in_text(text: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for token in text.split_whitespace() {
        let trimmed = token.trim_matches(|ch: char| {
            matches!(
                ch,
                '"' | '\'' | '`' | ',' | '.' | ':' | ';' | ')' | ']' | '}'
            )
        });
        if !trimmed.starts_with('/') {
            continue;
        }
        let normalized = trimmed.replace("\\ ", " ");
        let path = PathBuf::from(normalized);
        if path.is_absolute() && seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    paths
}

fn contains_fenced_code(text: &str) -> bool {
    text.contains("```")
}

fn extract_fenced_code_blocks(text: &str) -> Option<String> {
    let mut in_block = false;
    let mut current = Vec::new();
    let mut blocks = Vec::new();

    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            if in_block {
                let block = current.join("\n");
                if !block.trim().is_empty() {
                    blocks.push(block);
                }
                current.clear();
                in_block = false;
            } else {
                in_block = true;
            }
            continue;
        }
        if in_block {
            current.push(line.to_string());
        }
    }

    if blocks.is_empty() {
        None
    } else {
        Some(blocks.join("\n\n"))
    }
}

fn write_clipboard(text: &str) -> Result<(), Box<dyn std::error::Error>> {
    for program in [
        ("pbcopy", Vec::<&str>::new()),
        ("wl-copy", Vec::<&str>::new()),
        ("xclip", vec!["-selection", "clipboard"]),
    ] {
        let mut child = match Command::new(program.0)
            .args(program.1.iter().copied())
            .stdin(std::process::Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => continue,
        };
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        let status = child.wait()?;
        if status.success() {
            return Ok(());
        }
    }
    Err("no clipboard tool available. Install pbcopy, wl-copy, or xclip.".into())
}

fn collect_tool_uses(summary: &runtime::TurnSummary) -> Vec<serde_json::Value> {
    summary
        .assistant_messages
        .iter()
        .flat_map(|message| message.blocks.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, input } => Some(json!({
                "id": id,
                "name": name,
                "input": input,
            })),
            _ => None,
        })
        .collect()
}

fn collect_tool_results(summary: &runtime::TurnSummary) -> Vec<serde_json::Value> {
    summary
        .tool_results
        .iter()
        .flat_map(|message| message.blocks.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                tool_name,
                output,
                is_error,
            } => Some(json!({
                "tool_use_id": tool_use_id,
                "tool_name": tool_name,
                "output": output,
                "is_error": is_error,
            })),
            _ => None,
        })
        .collect()
}

fn collect_prompt_cache_events(summary: &runtime::TurnSummary) -> Vec<serde_json::Value> {
    summary
        .prompt_cache_events
        .iter()
        .map(|event| {
            json!({
                "unexpected": event.unexpected,
                "reason": event.reason,
                "previous_cache_read_input_tokens": event.previous_cache_read_input_tokens,
                "current_cache_read_input_tokens": event.current_cache_read_input_tokens,
                "token_drop": event.token_drop,
            })
        })
        .collect()
}

fn slash_command_completion_candidates_with_sessions(
    model: &str,
    active_session_id: Option<&str>,
    recent_session_ids: Vec<String>,
) -> Vec<String> {
    let mut completions = BTreeSet::new();

    for spec in slash_command_specs() {
        if !REPL_AVAILABLE_SLASH_COMMANDS.contains(&spec.name) {
            continue;
        }
        completions.insert(format!("/{}", spec.name));
        for alias in spec.aliases {
            completions.insert(format!("/{alias}"));
        }
    }

    for candidate in [
        "/bughunter ",
        "/clear --confirm",
        "/config ",
        "/config env",
        "/config hooks",
        "/config model",
        "/config provider",
        "/config plugins",
        "/mcp ",
        "/mcp list",
        "/mcp connect filesystem",
        "/mcp connect memory",
        "/mcp show ",
        "/export ",
        "/issue ",
        "/model ",
        "/permissions ",
        "/permissions read-only",
        "/permissions workspace-write",
        "/permissions danger-full-access",
        "/theme ",
        "/theme clawie1",
        "/theme chrome",
        "/theme classic",
        "/theme clawie-red",
        "/theme ocean",
        "/theme mint",
        "/theme lavender",
        "/experimental ",
        "/experimental status",
        "/experimental on",
        "/experimental off",
        "/plugin list",
        "/plugin install ",
        "/plugin enable ",
        "/plugin disable ",
        "/plugin uninstall ",
        "/plugin update ",
        "/plugins list",
        "/pr ",
        "/resume ",
        "/session list",
        "/session switch ",
        "/session fork ",
        "/teleport ",
        "/ultraplan ",
        "/agents help",
        "/mcp help",
        "/skills help",
    ] {
        completions.insert(candidate.to_string());
    }

    if let Some(active_session_id) = active_session_id.filter(|value| !value.trim().is_empty()) {
        completions.insert(format!("/resume {active_session_id}"));
        completions.insert(format!("/session switch {active_session_id}"));
    }

    for candidate in accessible_model_completion_candidates(model) {
        completions.insert(format!("/model {candidate}"));
    }

    for session_id in recent_session_ids
        .into_iter()
        .filter(|value| !value.trim().is_empty())
        .take(10)
    {
        completions.insert(format!("/resume {session_id}"));
        completions.insert(format!("/session switch {session_id}"));
    }

    completions.into_iter().collect()
}

fn accessible_model_completion_candidates(model: &str) -> BTreeSet<String> {
    let config = env::current_dir()
        .ok()
        .and_then(|cwd| ConfigLoader::default_for(cwd).load().ok());
    let active_provider = active_completion_provider(model, config.as_ref());
    let mut candidates = BTreeSet::new();

    for definition in builtin_model_definitions() {
        let provider = provider_key_for_kind(definition.provider);
        if provider_matches_active(provider, active_provider.as_deref()) {
            candidates.insert(definition.model.to_string());
        }
    }

    if let Some(config) = config.as_ref() {
        for configured_model in config.model_connections().models() {
            if configured_model_matches_active_provider(
                configured_model,
                active_provider.as_deref(),
            ) {
                candidates.insert(configured_model.model_name.clone());
                candidates.insert(configured_model.model.clone());
            }
        }
    }

    if !model.trim().is_empty() {
        let resolved = resolve_model_alias(model).to_string();
        if model_ref_matches_active_provider(model, active_provider.as_deref())
            || model_ref_matches_active_provider(&resolved, active_provider.as_deref())
        {
            candidates.insert(model.to_string());
            candidates.insert(resolved);
        }
    }

    if active_provider.as_deref() == Some("codex") {
        candidates.insert("codex".to_string());
    }

    candidates
}

fn active_completion_provider(
    model: &str,
    config: Option<&runtime::RuntimeConfig>,
) -> Option<String> {
    config
        .and_then(raw_provider_from_config)
        .or_else(|| {
            env::var(PROVIDER_PREFERENCE_ENV)
                .ok()
                .and_then(|value| normalize_provider_key(&value))
                .or_else(|| {
                    env::var("CLAW_PROVIDER_PREFERENCE")
                        .ok()
                        .and_then(|value| normalize_provider_key(&value))
                })
        })
        .or_else(|| model_provider_key(model))
        .or_else(|| config.and_then(|config| config.provider().and_then(normalize_provider_key)))
}

fn raw_provider_from_config(config: &runtime::RuntimeConfig) -> Option<String> {
    config
        .get("provider")
        .or_else(|| config.get("preferredProvider"))
        .and_then(|value| value.as_str())
        .and_then(normalize_provider_key)
}

fn configured_model_matches_active_provider(
    entry: &ModelConnectionDefinition,
    active_provider: Option<&str>,
) -> bool {
    let provider = entry
        .provider
        .as_deref()
        .and_then(normalize_provider_key)
        .or_else(|| model_provider_key(&entry.model));
    match active_provider {
        Some(active) => provider.as_deref() == Some(active),
        None => true,
    }
}

fn model_ref_matches_active_provider(model: &str, active_provider: Option<&str>) -> bool {
    let provider = model_provider_key(model);
    match active_provider {
        Some("codex") => model == "codex",
        Some(active) => provider.as_deref() == Some(active),
        None => true,
    }
}

fn provider_matches_active(provider: &str, active_provider: Option<&str>) -> bool {
    match active_provider {
        Some(active) => provider == active,
        None => true,
    }
}

fn model_provider_key(model: &str) -> Option<String> {
    if model == "codex" {
        return Some("codex".to_string());
    }
    metadata_for_model(model)
        .map(|metadata| provider_key_for_kind(metadata.provider).to_string())
        .or_else(|| {
            parse_model_ref(model, None)
                .map(|(provider, _)| provider)
                .and_then(|provider| normalize_provider_key(&provider))
        })
}

fn provider_key_for_kind(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Anthropic => "anthropic",
        ProviderKind::OpenAi => "openai",
        ProviderKind::Xai => "xai",
        ProviderKind::Gemini => "gemini",
        ProviderKind::Kimi => "kimi",
    }
}

fn normalize_provider_key(provider: &str) -> Option<String> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "anthropic" | "claude" => Some("anthropic".to_string()),
        "openai" | "gpt" => Some("openai".to_string()),
        "xai" | "grok" => Some("xai".to_string()),
        "gemini" | "google" => Some("gemini".to_string()),
        "kimi" | "moonshot" => Some("kimi".to_string()),
        "dashscope" => Some("dashscope".to_string()),
        "codex" | "codex-cli" | "codex_cli" => Some("codex".to_string()),
        "cli" | "local-cli" | "local_cli" | "command" => Some("cli".to_string()),
        _ => None,
    }
}

fn format_tool_call_start(name: &str, input: &str) -> String {
    let parsed: serde_json::Value =
        serde_json::from_str(input).unwrap_or(serde_json::Value::String(input.to_string()));

    // Compact timeline: one scannable line, no emoji noise.
    let (label, detail) = match name {
        "bash" | "Bash" => ("bash", format_bash_call(&parsed)),
        "read_file" | "Read" => ("read", extract_tool_path(&parsed)),
        "write_file" | "Write" => {
            let path = extract_tool_path(&parsed);
            let lines = parsed
                .get("content")
                .and_then(|value| value.as_str())
                .map_or(0, |content| content.lines().count());
            ("write", format!("{path} · {lines} lines"))
        }
        "edit_file" | "Edit" => {
            let path = extract_tool_path(&parsed);
            let old_value = parsed
                .get("old_string")
                .or_else(|| parsed.get("oldString"))
                .and_then(|value| value.as_str())
                .unwrap_or_default();
            let new_value = parsed
                .get("new_string")
                .or_else(|| parsed.get("newString"))
                .and_then(|value| value.as_str())
                .unwrap_or_default();
            let preview = format_patch_preview(old_value, new_value)
                .unwrap_or_default()
                .replace('\n', " ");
            (
                "edit",
                if preview.is_empty() {
                    path
                } else {
                    format!("{path} · {preview}")
                },
            )
        }
        "glob_search" | "Glob" => ("glob", describe_tool_progress(name, input)),
        "grep_search" | "Grep" => ("grep", describe_tool_progress(name, input)),
        "web_search" | "WebSearch" => ("web", describe_tool_progress(name, input)),
        _ => (name, summarize_tool_payload(input)),
    };

    // format_tool_timeline_line already includes leading spaces.
    format_tool_timeline_line(label, &detail).trim_start().to_string()
}

fn format_tool_result(name: &str, output: &str, is_error: bool) -> String {
    let icon = if is_error {
        "\x1b[1;31m✗\x1b[0m"
    } else {
        "\x1b[1;32m✓\x1b[0m"
    };
    if is_error {
        let summary = truncate_for_summary(output.trim(), 160);
        return if summary.is_empty() {
            format!("{icon} \x1b[38;5;245m{name}\x1b[0m")
        } else {
            format!("{icon} \x1b[38;5;245m{name}\x1b[0m\n\x1b[38;5;203m{summary}\x1b[0m")
        };
    }

    let parsed: serde_json::Value =
        serde_json::from_str(output).unwrap_or(serde_json::Value::String(output.to_string()));
    match name {
        "bash" | "Bash" => format_bash_result(icon, &parsed),
        "read_file" | "Read" => format_read_result(icon, &parsed),
        "write_file" | "Write" => format_write_result(icon, &parsed),
        "edit_file" | "Edit" => format_edit_result(icon, &parsed),
        "glob_search" | "Glob" => format_glob_result(icon, &parsed),
        "grep_search" | "Grep" => format_grep_result(icon, &parsed),
        _ => format_generic_tool_result(icon, name, &parsed),
    }
}

const DISPLAY_TRUNCATION_NOTICE: &str =
    "\x1b[2m… output truncated for display; full result preserved in session.\x1b[0m";
const READ_DISPLAY_MAX_LINES: usize = 80;
const READ_DISPLAY_MAX_CHARS: usize = 6_000;
const TOOL_OUTPUT_DISPLAY_MAX_LINES: usize = 60;
const TOOL_OUTPUT_DISPLAY_MAX_CHARS: usize = 4_000;

fn extract_tool_path(parsed: &serde_json::Value) -> String {
    parsed
        .get("file_path")
        .or_else(|| parsed.get("filePath"))
        .or_else(|| parsed.get("path"))
        .and_then(|value| value.as_str())
        .unwrap_or("?")
        .to_string()
}

fn format_search_start(label: &str, parsed: &serde_json::Value) -> String {
    let pattern = parsed
        .get("pattern")
        .and_then(|value| value.as_str())
        .unwrap_or("?");
    let scope = parsed
        .get("path")
        .and_then(|value| value.as_str())
        .unwrap_or(".");
    format!("{label} {pattern}\n\x1b[2min {scope}\x1b[0m")
}

fn format_patch_preview(old_value: &str, new_value: &str) -> Option<String> {
    if old_value.is_empty() && new_value.is_empty() {
        return None;
    }
    Some(format!(
        "\x1b[38;5;203m- {}\x1b[0m\n\x1b[38;5;70m+ {}\x1b[0m",
        truncate_for_summary(first_visible_line(old_value), 72),
        truncate_for_summary(first_visible_line(new_value), 72)
    ))
}

fn format_bash_call(parsed: &serde_json::Value) -> String {
    let command = parsed
        .get("command")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    if command.is_empty() {
        String::new()
    } else {
        format!(
            "\x1b[48;5;236;38;5;255m $ {} \x1b[0m",
            truncate_for_summary(command, 160)
        )
    }
}

fn first_visible_line(text: &str) -> &str {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(text)
}

fn format_bash_result(icon: &str, parsed: &serde_json::Value) -> String {
    use std::fmt::Write as _;

    let mut lines = vec![format!("{icon} \x1b[38;5;245mbash\x1b[0m")];
    if let Some(task_id) = parsed
        .get("backgroundTaskId")
        .and_then(|value| value.as_str())
    {
        write!(&mut lines[0], " backgrounded ({task_id})").expect("write to string");
    } else if let Some(status) = parsed
        .get("returnCodeInterpretation")
        .and_then(|value| value.as_str())
        .filter(|status| !status.is_empty())
    {
        write!(&mut lines[0], " {status}").expect("write to string");
    }

    if let Some(stdout) = parsed.get("stdout").and_then(|value| value.as_str()) {
        if !stdout.trim().is_empty() {
            lines.push(truncate_output_for_display(
                stdout,
                TOOL_OUTPUT_DISPLAY_MAX_LINES,
                TOOL_OUTPUT_DISPLAY_MAX_CHARS,
            ));
        }
    }
    if let Some(stderr) = parsed.get("stderr").and_then(|value| value.as_str()) {
        if !stderr.trim().is_empty() {
            lines.push(format!(
                "\x1b[38;5;203m{}\x1b[0m",
                truncate_output_for_display(
                    stderr,
                    TOOL_OUTPUT_DISPLAY_MAX_LINES,
                    TOOL_OUTPUT_DISPLAY_MAX_CHARS,
                )
            ));
        }
    }

    lines.join("\n\n")
}

fn format_read_result(icon: &str, parsed: &serde_json::Value) -> String {
    let kind = parsed
        .get("type")
        .and_then(|value| value.as_str())
        .unwrap_or("text");
    let file = parsed.get("file").unwrap_or(parsed);
    let path = extract_tool_path(file);
    let start_line = file
        .get("startLine")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1);
    let num_lines = file
        .get("numLines")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let total_lines = file
        .get("totalLines")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(num_lines);
    let content = file
        .get("content")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    let end_line = start_line.saturating_add(num_lines.saturating_sub(1));
    let label = if kind == "directory" { "Open" } else { "Read" };
    let emoji = if kind == "directory" { "📁" } else { "📄" };

    format!(
        "{icon} \x1b[2m{emoji} {label} {path} (lines {}-{} of {})\x1b[0m\n{}",
        start_line,
        end_line.max(start_line),
        total_lines,
        truncate_output_for_display(content, READ_DISPLAY_MAX_LINES, READ_DISPLAY_MAX_CHARS)
    )
}

fn format_write_result(icon: &str, parsed: &serde_json::Value) -> String {
    let path = extract_tool_path(parsed);
    let line_count = parsed
        .get("content")
        .and_then(|value| value.as_str())
        .map_or(0, |content| content.lines().count());
    let preview = format_structured_patch_preview(parsed);
    let summary = format!(
        "{icon} \x1b[1;32mwrite\x1b[0m \x1b[38;5;245m{path}\x1b[0m \x1b[2m({line_count} lines)\x1b[0m",
    );
    match preview {
        Some(preview) => format!("{summary}\n{preview}"),
        None => summary,
    }
}

fn format_structured_patch_preview(parsed: &serde_json::Value) -> Option<String> {
    let hunks = parsed.get("structuredPatch")?.as_array()?;
    let mut preview = Vec::new();
    let mut truncated = false;
    for hunk in hunks.iter().take(3) {
        let lines = hunk.get("lines")?.as_array()?;
        for (index, line) in lines.iter().filter_map(|value| value.as_str()).enumerate() {
            if index >= 8 {
                truncated = true;
                break;
            }
            preview.push(format!("  - {}", colorize_patch_line(line)));
        }
    }
    if hunks.len() > 3 {
        truncated = true;
    }
    if preview.is_empty() {
        None
    } else {
        if truncated {
            preview.push("  - \x1b[2m… more changes hidden\x1b[0m".to_string());
        }
        Some(preview.join("\n"))
    }
}

fn colorize_patch_line(line: &str) -> String {
    match line.chars().next() {
        Some('+') => format!("\x1b[38;5;70m{line}\x1b[0m"),
        Some('-') => format!("\x1b[38;5;203m{line}\x1b[0m"),
        Some('@') => format!("\x1b[38;5;117m{line}\x1b[0m"),
        _ => format!("\x1b[2m{line}\x1b[0m"),
    }
}

fn format_edit_result(icon: &str, parsed: &serde_json::Value) -> String {
    let path = extract_tool_path(parsed);
    let suffix = if parsed
        .get("replaceAll")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        " (replace all)"
    } else {
        ""
    };
    let preview = format_structured_patch_preview(parsed).or_else(|| {
        let old_value = parsed
            .get("oldString")
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        let new_value = parsed
            .get("newString")
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        format_patch_preview(old_value, new_value)
    });

    match preview {
        Some(preview) => {
            format!("{icon} \x1b[1;33medit\x1b[0m \x1b[38;5;245m{path}{suffix}\x1b[0m\n{preview}")
        }
        None => format!("{icon} \x1b[1;33medit\x1b[0m \x1b[38;5;245m{path}{suffix}\x1b[0m"),
    }
}

fn format_glob_result(icon: &str, parsed: &serde_json::Value) -> String {
    let num_files = parsed
        .get("numFiles")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let filenames = parsed
        .get("filenames")
        .and_then(|value| value.as_array())
        .map(|files| {
            files
                .iter()
                .filter_map(|value| value.as_str())
                .take(8)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if filenames.is_empty() {
        format!("{icon} \x1b[38;5;245mglob\x1b[0m matched {num_files} files")
    } else {
        let list = filenames
            .lines()
            .map(|line| format!("  - {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{icon} \x1b[38;5;245mglob\x1b[0m matched {num_files} files\n{list}")
    }
}

fn format_grep_result(icon: &str, parsed: &serde_json::Value) -> String {
    let num_matches = parsed
        .get("numMatches")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let num_files = parsed
        .get("numFiles")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let content = parsed
        .get("content")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    let filenames = parsed
        .get("filenames")
        .and_then(|value| value.as_array())
        .map(|files| {
            files
                .iter()
                .filter_map(|value| value.as_str())
                .take(8)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let summary =
        format!("{icon} \x1b[38;5;245mgrep\x1b[0m {num_matches} matches across {num_files} files");
    if !content.trim().is_empty() {
        format!(
            "{summary}\n{}",
            truncate_output_for_display(
                content,
                TOOL_OUTPUT_DISPLAY_MAX_LINES,
                TOOL_OUTPUT_DISPLAY_MAX_CHARS,
            )
            .lines()
            .map(|line| format!("  - {line}"))
            .collect::<Vec<_>>()
            .join("\n")
        )
    } else if !filenames.is_empty() {
        let list = filenames
            .lines()
            .map(|line| format!("  - {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{summary}\n{list}")
    } else {
        summary
    }
}

fn format_generic_tool_result(icon: &str, name: &str, parsed: &serde_json::Value) -> String {
    let rendered_output = match parsed {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => String::new(),
        serde_json::Value::Object(_) | serde_json::Value::Array(_) => {
            serde_json::to_string_pretty(parsed).unwrap_or_else(|_| parsed.to_string())
        }
        _ => parsed.to_string(),
    };
    let preview = truncate_output_for_display(
        &rendered_output,
        TOOL_OUTPUT_DISPLAY_MAX_LINES,
        TOOL_OUTPUT_DISPLAY_MAX_CHARS,
    );

    if preview.is_empty() {
        format!("{icon} \x1b[38;5;245m{name}\x1b[0m")
    } else if preview.contains('\n') {
        format!("{icon} \x1b[38;5;245m{name}\x1b[0m\n{preview}")
    } else {
        format!("{icon} \x1b[38;5;245m{name}:\x1b[0m {preview}")
    }
}

fn summarize_tool_payload(payload: &str) -> String {
    let compact = match serde_json::from_str::<serde_json::Value>(payload) {
        Ok(value) => value.to_string(),
        Err(_) => payload.trim().to_string(),
    };
    truncate_for_summary(&compact, 96)
}

fn truncate_for_summary(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let truncated = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn truncate_output_for_display(content: &str, max_lines: usize, max_chars: usize) -> String {
    let original = content.trim_end_matches('\n');
    if original.is_empty() {
        return String::new();
    }

    let mut preview_lines = Vec::new();
    let mut used_chars = 0usize;
    let mut truncated = false;

    for (index, line) in original.lines().enumerate() {
        if index >= max_lines {
            truncated = true;
            break;
        }

        let newline_cost = usize::from(!preview_lines.is_empty());
        let available = max_chars.saturating_sub(used_chars + newline_cost);
        if available == 0 {
            truncated = true;
            break;
        }

        let line_chars = line.chars().count();
        if line_chars > available {
            preview_lines.push(line.chars().take(available).collect::<String>());
            truncated = true;
            break;
        }

        preview_lines.push(line.to_string());
        used_chars += newline_cost + line_chars;
    }

    let mut preview = preview_lines.join("\n");
    if truncated {
        if !preview.is_empty() {
            preview.push('\n');
        }
        preview.push_str(DISPLAY_TRUNCATION_NOTICE);
    }
    preview
}

fn push_output_block(
    block: OutputContentBlock,
    out: &mut (impl Write + ?Sized),
    events: &mut Vec<AssistantEvent>,
    pending_tool: &mut Option<(String, String, String)>,
    streaming_tool_input: bool,
) -> Result<(), RuntimeError> {
    match block {
        OutputContentBlock::Text { text } => {
            if !text.is_empty() {
                // Same left-aligned vertical stack as the main reply path.
                let renderer = TerminalRenderer::new();
                let mut header = false;
                write_structured_reply(out, &renderer, &text, &mut header)
                    .map_err(|error| RuntimeError::new(error.to_string()))?;
                events.push(AssistantEvent::TextDelta(text));
            }
        }
        OutputContentBlock::ToolUse { id, name, input } => {
            // During streaming, the initial content_block_start has an empty input ({}).
            // The real input arrives via input_json_delta events. In
            // non-streaming responses, preserve a legitimate empty object.
            let initial_input = if streaming_tool_input
                && input.is_object()
                && input.as_object().is_some_and(serde_json::Map::is_empty)
            {
                String::new()
            } else {
                input.to_string()
            };
            *pending_tool = Some((id, name, initial_input));
        }
        OutputContentBlock::Thinking { .. } | OutputContentBlock::RedactedThinking { .. } => {}
    }
    Ok(())
}

fn response_to_events(
    response: MessageResponse,
    out: &mut (impl Write + ?Sized),
) -> Result<Vec<AssistantEvent>, RuntimeError> {
    let mut events = Vec::new();
    let mut pending_tool = None;

    for block in response.content {
        push_output_block(block, out, &mut events, &mut pending_tool, false)?;
        if let Some((id, name, input)) = pending_tool.take() {
            events.push(AssistantEvent::ToolUse { id, name, input });
        }
    }

    events.push(AssistantEvent::Usage(response.usage.token_usage()));
    events.push(AssistantEvent::MessageStop);
    Ok(events)
}

fn push_prompt_cache_record(client: &ProviderClient, events: &mut Vec<AssistantEvent>) {
    if let Some(record) = client.take_last_prompt_cache_record() {
        if let Some(event) = prompt_cache_record_to_runtime_event(record) {
            events.push(AssistantEvent::PromptCache(event));
        }
    }
}

fn prompt_cache_record_to_runtime_event(
    record: api::PromptCacheRecord,
) -> Option<PromptCacheEvent> {
    let cache_break = record.cache_break?;
    Some(PromptCacheEvent {
        unexpected: cache_break.unexpected,
        reason: cache_break.reason,
        previous_cache_read_input_tokens: cache_break.previous_cache_read_input_tokens,
        current_cache_read_input_tokens: cache_break.current_cache_read_input_tokens,
        token_drop: cache_break.token_drop,
    })
}

struct CliToolExecutor {
    renderer: TerminalRenderer,
    emit_output: bool,
    allowed_tools: Option<AllowedToolSet>,
    tool_registry: GlobalToolRegistry,
    mcp_state: Option<Arc<Mutex<RuntimeMcpState>>>,
}

impl CliToolExecutor {
    fn new(
        allowed_tools: Option<AllowedToolSet>,
        emit_output: bool,
        tool_registry: GlobalToolRegistry,
        mcp_state: Option<Arc<Mutex<RuntimeMcpState>>>,
    ) -> Self {
        Self {
            renderer: TerminalRenderer::new(),
            emit_output,
            allowed_tools,
            tool_registry,
            mcp_state,
        }
    }

    fn execute_search_tool(&self, value: serde_json::Value) -> Result<String, ToolError> {
        let input: ToolSearchRequest = serde_json::from_value(value)
            .map_err(|error| ToolError::new(format!("invalid tool input JSON: {error}")))?;
        let (pending_mcp_servers, mcp_degraded) = self
            .mcp_state
            .as_ref()
            .map(|state| {
                let state = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (state.pending_servers(), state.degraded_report())
            })
            .unwrap_or((None, None));
        serde_json::to_string_pretty(&self.tool_registry.search(
            &input.query,
            input.max_results.unwrap_or(5),
            pending_mcp_servers,
            mcp_degraded,
        ))
        .map_err(|error| ToolError::new(error.to_string()))
    }

    fn execute_runtime_tool(
        &self,
        tool_name: &str,
        value: serde_json::Value,
    ) -> Result<String, ToolError> {
        let Some(mcp_state) = &self.mcp_state else {
            return Err(ToolError::new(format!(
                "runtime tool `{tool_name}` is unavailable without configured MCP servers"
            )));
        };
        let mut mcp_state = mcp_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        match tool_name {
            "MCPTool" => {
                let input: McpToolRequest = serde_json::from_value(value)
                    .map_err(|error| ToolError::new(format!("invalid tool input JSON: {error}")))?;
                let qualified_name = input
                    .qualified_name
                    .or(input.tool)
                    .ok_or_else(|| ToolError::new("missing required field `qualifiedName`"))?;
                mcp_state.call_tool(&qualified_name, input.arguments)
            }
            "ListMcpResourcesTool" => {
                let input: ListMcpResourcesRequest = serde_json::from_value(value)
                    .map_err(|error| ToolError::new(format!("invalid tool input JSON: {error}")))?;
                match input.server {
                    Some(server_name) => mcp_state.list_resources_for_server(&server_name),
                    None => mcp_state.list_resources_for_all_servers(),
                }
            }
            "ReadMcpResourceTool" => {
                let input: ReadMcpResourceRequest = serde_json::from_value(value)
                    .map_err(|error| ToolError::new(format!("invalid tool input JSON: {error}")))?;
                mcp_state.read_resource(&input.server, &input.uri)
            }
            _ => mcp_state.call_tool(tool_name, Some(value)),
        }
    }
}

impl ToolExecutor for CliToolExecutor {
    fn execute(&mut self, tool_name: &str, input: &str) -> Result<String, ToolError> {
        if self
            .allowed_tools
            .as_ref()
            .is_some_and(|allowed| !allowed.contains(tool_name))
        {
            return Err(ToolError::new(format!(
                "tool `{tool_name}` is not enabled by the current --allowedTools setting"
            )));
        }
        let value = serde_json::from_str(input)
            .map_err(|error| ToolError::new(format!("invalid tool input JSON: {error}")))?;
        let result = if tool_name == "ToolSearch" {
            self.execute_search_tool(value)
        } else if self.tool_registry.has_runtime_tool(tool_name) {
            self.execute_runtime_tool(tool_name, value)
        } else {
            self.tool_registry
                .execute(tool_name, &value)
                .map_err(ToolError::new)
        };
        match result {
            Ok(output) => {
                if self.emit_output {
                    let markdown = format_tool_result(tool_name, &output, false);
                    self.renderer
                        .stream_markdown(&markdown, &mut io::stdout())
                        .map_err(|error| ToolError::new(error.to_string()))?;
                }
                Ok(output)
            }
            Err(error) => {
                if self.emit_output {
                    let markdown = format_tool_result(tool_name, &error.to_string(), true);
                    self.renderer
                        .stream_markdown(&markdown, &mut io::stdout())
                        .map_err(|stream_error| ToolError::new(stream_error.to_string()))?;
                }
                Err(error)
            }
        }
    }
}

fn permission_policy(
    mode: PermissionMode,
    feature_config: &runtime::RuntimeFeatureConfig,
    tool_registry: &GlobalToolRegistry,
) -> Result<PermissionPolicy, String> {
    Ok(tool_registry.permission_specs(None)?.into_iter().fold(
        PermissionPolicy::new(mode).with_permission_rules(feature_config.permission_rules()),
        |policy, (name, required_permission)| {
            policy.with_tool_requirement(name, required_permission)
        },
    ))
}

fn convert_messages(messages: &[ConversationMessage]) -> Vec<InputMessage> {
    messages
        .iter()
        .filter_map(|message| {
            let role = match message.role {
                MessageRole::System | MessageRole::User | MessageRole::Tool => "user",
                MessageRole::Assistant => "assistant",
            };
            let content = message
                .blocks
                .iter()
                .map(|block| match block {
                    ContentBlock::Text { text } => InputContentBlock::Text { text: text.clone() },
                    ContentBlock::ToolUse { id, name, input } => InputContentBlock::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        input: serde_json::from_str(input)
                            .unwrap_or_else(|_| serde_json::json!({ "raw": input })),
                    },
                    ContentBlock::ToolResult {
                        tool_use_id,
                        output,
                        is_error,
                        ..
                    } => InputContentBlock::ToolResult {
                        tool_use_id: tool_use_id.clone(),
                        content: vec![ToolResultContentBlock::Text {
                            text: output.clone(),
                        }],
                        is_error: *is_error,
                    },
                })
                .collect::<Vec<_>>();
            (!content.is_empty()).then(|| InputMessage {
                role: role.to_string(),
                content,
            })
        })
        .collect()
}

#[allow(clippy::too_many_lines)]
fn print_help_to(out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "claw v{VERSION}")?;
    writeln!(out)?;
    writeln!(out, "Usage:")?;
    writeln!(
        out,
        "  claw [--model MODEL] [--allowedTools TOOL[,TOOL...]]"
    )?;
    writeln!(out, "      Start the interactive REPL")?;
    writeln!(
        out,
        "  claw [--model MODEL] [--output-format text|json] prompt TEXT"
    )?;
    writeln!(out, "      Send one prompt and exit")?;
    writeln!(
        out,
        "  claw [--model MODEL] [--output-format text|json] TEXT"
    )?;
    writeln!(out, "      Shorthand non-interactive prompt mode")?;
    writeln!(
        out,
        "  claw --resume [SESSION.jsonl|session-id|latest] [/status] [/compact] [...]"
    )?;
    writeln!(
        out,
        "      Inspect or maintain a saved session without entering the REPL"
    )?;
    writeln!(out, "  claw help")?;
    writeln!(out, "      Alias for --help")?;
    writeln!(out, "  claw version")?;
    writeln!(out, "      Alias for --version")?;
    writeln!(out, "  claw status")?;
    writeln!(
        out,
        "      Show the current local workspace status snapshot"
    )?;
    writeln!(out, "  claw sandbox")?;
    writeln!(out, "      Show the current sandbox isolation snapshot")?;
    writeln!(out, "  claw providers")?;
    writeln!(
        out,
        "      List supported model providers and required env vars"
    )?;
    writeln!(out, "  claw experimental [status|on|off]")?;
    writeln!(out, "      Toggle experimental uninterrupted agent mode")?;
    writeln!(out, "  claw dump-manifests")?;
    writeln!(out, "  claw bootstrap-plan")?;
    writeln!(out, "  claw agents")?;
    writeln!(out, "  claw mcp")?;
    writeln!(out, "  claw skills")?;
    writeln!(out, "  claw system-prompt [--cwd PATH] [--date YYYY-MM-DD]")?;
    writeln!(out, "  claw login")?;
    writeln!(out, "  claw logout")?;
    writeln!(out, "  claw init")?;
    writeln!(out, "  claw setup")?;
    writeln!(out)?;
    writeln!(out, "Flags:")?;
    writeln!(
        out,
        "  --model MODEL              Override the active model"
    )?;
    writeln!(
        out,
        "  --output-format FORMAT     Non-interactive output format: text or json"
    )?;
    writeln!(
        out,
        "  --permission-mode MODE     Set read-only, workspace-write, or danger-full-access"
    )?;
    writeln!(
        out,
        "  --theme THEME              Set clawie1, chrome, classic, clawie-red, ocean, mint, or lavender"
    )?;
    writeln!(
        out,
        "  --dangerously-skip-permissions  Skip all permission checks"
    )?;
    writeln!(
        out,
        "  --allowedTools TOOLS       Restrict enabled tools (repeatable; comma-separated aliases supported)"
    )?;
    writeln!(
        out,
        "  --version, -V              Print version and build information locally"
    )?;
    writeln!(out)?;
    writeln!(out, "Interactive slash commands:")?;
    writeln!(out, "{}", render_slash_command_help())?;
    writeln!(out)?;
    let resume_commands = resume_supported_slash_commands()
        .into_iter()
        .map(|spec| match spec.argument_hint {
            Some(argument_hint) => format!("/{} {}", spec.name, argument_hint),
            None => format!("/{}", spec.name),
        })
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(out, "Resume-safe commands: {resume_commands}")?;
    writeln!(out)?;
    writeln!(out, "Session shortcuts:")?;
    writeln!(
        out,
        "  REPL turns auto-save to ~/.claw/sessions/<session-id>.{PRIMARY_SESSION_EXTENSION}"
    )?;
    writeln!(
        out,
        "  Use `{LATEST_SESSION_REFERENCE}` with --resume, /resume, or /session switch to target the newest saved session"
    )?;
    writeln!(
        out,
        "  Use /session list in the REPL to browse managed sessions"
    )?;
    writeln!(out, "Examples:")?;
    writeln!(out, "  claw --model claude-opus \"summarize this repo\"")?;
    writeln!(
        out,
        "  claw --output-format json prompt \"explain src/main.rs\""
    )?;
    writeln!(
        out,
        "  claw --allowedTools read,glob \"summarize Cargo.toml\""
    )?;
    writeln!(out, "  claw --resume {LATEST_SESSION_REFERENCE}")?;
    writeln!(
        out,
        "  claw --resume {LATEST_SESSION_REFERENCE} /status /diff /export notes.txt"
    )?;
    writeln!(out, "  claw providers")?;
    writeln!(out, "  claw experimental on")?;
    writeln!(out, "  claw agents")?;
    writeln!(out, "  claw mcp show my-server")?;
    writeln!(out, "  claw /skills")?;
    writeln!(out, "  claw login")?;
    writeln!(out, "  claw init")?;
    Ok(())
}

fn print_help() {
    let _ = print_help_to(&mut io::stdout());
}

#[cfg(test)]
mod tests {
    #[test]
    fn terminal_theme_is_saved_and_invalid_values_are_ignored() {
        let root = temp_dir();
        let path = root.join("terminal-theme");
        assert_eq!(super::read_saved_terminal_theme(&path), None);
        super::save_terminal_theme(&path, super::TerminalTheme::Chrome).unwrap();
        assert_eq!(super::read_saved_terminal_theme(&path), Some(super::TerminalTheme::Chrome));
        super::save_terminal_theme(&path, super::TerminalTheme::ClawieRed).unwrap();
        assert_eq!(super::read_saved_terminal_theme(&path), Some(super::TerminalTheme::ClawieRed));
        fs::write(&path, "invalid").unwrap();
        assert_eq!(super::read_saved_terminal_theme(&path), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_approval_is_limited_to_the_same_folder() {
        let root = temp_dir();
        let first = root.join("first"); let second = root.join("second");
        fs::create_dir_all(&first).unwrap(); fs::create_dir_all(&second).unwrap();
        assert!(super::workspace_approval_matches(&first, Some(&first.join("."))));
        assert!(!super::workspace_approval_matches(&second, Some(&first)));
        assert!(!super::workspace_approval_matches(&first, None));
        assert!(!super::workspace_approval_matches(&first, Some(&root.join("missing"))));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tab_title_uses_first_conversation_and_preview() {
        let mut session = super::Session::new();
        assert_eq!(super::session_tab_title(&session, None), None);
        assert_eq!(super::session_tab_title(&session, Some("  Build   a site  ")), Some("Build a site".into()));
        session.push_user_text("Fix the payment checkout").unwrap();
        session.push_user_text("Then add a receipt").unwrap();
        assert_eq!(super::session_tab_title(&session, Some("Another prompt")), Some("Fix the payment checkout".into()));
    }

    use super::{
        build_runtime_plugin_state_with_loader, build_runtime_with_plugin_state,
        cli_api_adapter_for_model, create_managed_session_handle, describe_tool_progress,
        expand_file_mentions_with_roots, extract_file_mentions, filter_tool_specs,
        final_assistant_text_or_fallback, format_bughunter_report, format_commit_preflight_report,
        format_commit_skipped_report, format_compact_report, format_compact_suggestion,
        format_cost_report,
        format_experimental_report, format_internal_prompt_progress_line, format_issue_report,
        format_model_report, format_model_switch_report, format_permissions_report,
        format_permissions_switch_report, format_pr_report, format_providers_report,
        format_resume_report, format_status_report, format_theme_report,
        format_theme_switch_report, format_tool_call_start, format_tool_result,
        format_ultraplan_report, format_unknown_slash_command,
        format_unknown_slash_command_message, normalize_permission_mode, parse_args,
        parse_git_status_branch, parse_git_status_metadata_for, parse_git_workspace_summary,
        permission_policy, persist_provider_api_key, print_help_to, push_output_block,
        render_config_report, render_diff_report, render_diff_report_for, render_memory_report,
        render_repl_help, render_resume_usage, resolve_config_value, resolve_model_alias,
        resolve_session_reference, response_to_events, resume_supported_slash_commands,
        run_resume_command, slash_command_completion_candidates_with_sessions, status_context,
        thinking_label_at,
        upsert_export_line, validate_no_args, write_mcp_server_fixture, write_structured_reply,
        ApiRequest, CliAction, CliApiAdapter, CliOutputFormat, CliToolExecutor,
        CodexCliRuntimeClient, GitWorkspaceSummary, InternalPromptProgressEvent,
        InternalPromptProgressState, LiveCli, SlashCommand, StatusUsage, TokenUsage, DEFAULT_MODEL,
        REPL_AVAILABLE_SLASH_COMMANDS, THINKING_LABEL_INTERVAL, THINKING_LABELS,
    };
    use crate::render::{
        active_terminal_theme, set_active_terminal_theme, TerminalRenderer, TerminalTheme,
    };
    use api::{MessageResponse, OutputContentBlock, Usage};
    use plugins::{
        PluginManager, PluginManagerConfig, PluginTool, PluginToolDefinition, PluginToolPermission,
    };
    use runtime::{
        AssistantEvent, ConfigLoader, ContentBlock, ConversationMessage, MessageRole,
        PermissionMode, Session, ToolExecutor,
    };
    use serde_json::json;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Mutex, MutexGuard, OnceLock};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tools::GlobalToolRegistry;

    fn registry_with_plugin_tool() -> GlobalToolRegistry {
        GlobalToolRegistry::with_plugin_tools(vec![PluginTool::new(
            "plugin-demo@external",
            "plugin-demo",
            PluginToolDefinition {
                name: "plugin_echo".to_string(),
                description: Some("Echo plugin payload".to_string()),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "message": { "type": "string" }
                    },
                    "required": ["message"],
                    "additionalProperties": false
                }),
            },
            "echo".to_string(),
            Vec::new(),
            PluginToolPermission::WorkspaceWrite,
            None,
        )])
        .expect("plugin tool registry should build")
    }

    fn strip_test_ansi(input: &str) -> String {
        let mut output = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                output.push(ch);
            }
        }
        output
    }

    fn temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time should be after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("rusty-claude-cli-{nanos}"))
    }

    #[test]
    fn thinking_labels_rotate_during_active_work() {
        assert_eq!(thinking_label_at(Duration::ZERO), "pondering...");
        assert_eq!(
            thinking_label_at(THINKING_LABEL_INTERVAL),
            "contemplating..."
        );
        assert_eq!(
            thinking_label_at(THINKING_LABEL_INTERVAL * 3),
            "building..."
        );
        assert_eq!(
            thinking_label_at(THINKING_LABEL_INTERVAL * 6),
            "got it!"
        );
        assert!(THINKING_LABELS.contains(&"contemplating..."));
        assert!(THINKING_LABELS.contains(&"debugging..."));
        assert!(THINKING_LABELS.contains(&"got it!"));
        assert_eq!(
            thinking_label_at(THINKING_LABEL_INTERVAL * THINKING_LABELS.len() as u32),
            "pondering..."
        );
    }

    #[test]
    fn extracts_file_mentions_without_treating_emails_as_mentions() {
        assert_eq!(
            extract_file_mentions("read @README.md and @\"Project Plan.md\" but not me@test.dev"),
            vec!["README.md".to_string(), "Project Plan.md".to_string()]
        );
    }

    #[test]
    fn expands_exact_file_mentions_with_preview_context() {
        let root = temp_dir();
        fs::create_dir_all(root.join("docs")).expect("create docs");
        fs::write(
            root.join("docs").join("plan.md"),
            "Ship the @ mention resolver\n",
        )
        .expect("write plan");

        let expanded = expand_file_mentions_with_roots("summarize @docs/plan.md", &root, None);

        assert!(expanded.contains("<local_file_mentions>"));
        assert!(expanded.contains("Ship the @ mention resolver"));
        assert!(expanded.contains("docs/plan.md"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn expands_quoted_mentions_from_documents_root() {
        let root = temp_dir();
        let home = temp_dir();
        let documents = home.join("Documents");
        fs::create_dir_all(&documents).expect("create documents");
        fs::write(
            documents.join("Project Plan.md"),
            "Document from computer\n",
        )
        .expect("write document");

        let expanded = expand_file_mentions_with_roots(
            "use @\"Project Plan.md\" for context",
            &root,
            Some(&home),
        );

        assert!(expanded.contains("Project Plan.md"));
        assert!(expanded.contains("Document from computer"));

        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn unresolved_mentions_are_reported_as_missing() {
        let root = temp_dir();
        fs::create_dir_all(&root).expect("create root");

        let expanded = expand_file_mentions_with_roots("open @missing-notes.md", &root, None);

        assert!(expanded.contains("@missing-notes.md: no matching local file was found"));

        let _ = fs::remove_dir_all(root);
    }

    fn git(args: &[&str], cwd: &Path) {
        let status = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .status()
            .expect("git command should run");
        assert!(
            status.success(),
            "git command failed: git {}",
            args.join(" ")
        );
    }

    struct EnvGuard {
        _mutex_guard: std::sync::MutexGuard<'static, ()>,
        original_config_home: Option<String>,
        original_permission_mode: Option<String>,
        temp_dir_path: Option<std::path::PathBuf>,
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(ref val) = self.original_config_home {
                std::env::set_var("CLAW_CONFIG_HOME", val);
            } else {
                std::env::remove_var("CLAW_CONFIG_HOME");
            }
            if let Some(ref val) = self.original_permission_mode {
                std::env::set_var("RUSTY_CLAUDE_PERMISSION_MODE", val);
            } else {
                std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE");
            }
            if let Some(ref path) = self.temp_dir_path {
                let _ = std::fs::remove_dir_all(path);
            }
        }
    }

    fn env_lock() -> EnvGuard {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let guard = LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let original_config_home = std::env::var("CLAW_CONFIG_HOME").ok();
        let original_permission_mode = std::env::var("RUSTY_CLAUDE_PERMISSION_MODE").ok();

        let tdir = temp_dir();
        let _ = std::fs::create_dir_all(&tdir);

        std::env::set_var("CLAW_CONFIG_HOME", &tdir);
        std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE");

        EnvGuard {
            _mutex_guard: guard,
            original_config_home,
            original_permission_mode,
            temp_dir_path: Some(tdir),
        }
    }

    fn with_current_dir<T>(cwd: &Path, f: impl FnOnce() -> T) -> T {
        let _guard = cwd_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = std::env::current_dir().expect("cwd should load");
        std::env::set_current_dir(cwd).expect("cwd should change");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        std::env::set_current_dir(previous).expect("cwd should restore");
        match result {
            Ok(value) => value,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    fn write_plugin_fixture(root: &Path, name: &str, include_hooks: bool, include_lifecycle: bool) {
        fs::create_dir_all(root.join(".claude-plugin")).expect("manifest dir");
        if include_hooks {
            fs::create_dir_all(root.join("hooks")).expect("hooks dir");
            fs::write(
                root.join("hooks").join("pre.sh"),
                "#!/bin/sh\nprintf 'plugin pre hook'\n",
            )
            .expect("write hook");
        }
        if include_lifecycle {
            fs::create_dir_all(root.join("lifecycle")).expect("lifecycle dir");
            fs::write(
                root.join("lifecycle").join("init.sh"),
                "#!/bin/sh\nprintf 'init\\n' >> lifecycle.log\n",
            )
            .expect("write init lifecycle");
            fs::write(
                root.join("lifecycle").join("shutdown.sh"),
                "#!/bin/sh\nprintf 'shutdown\\n' >> lifecycle.log\n",
            )
            .expect("write shutdown lifecycle");
        }

        let hooks = if include_hooks {
            ",\n  \"hooks\": {\n    \"PreToolUse\": [\"./hooks/pre.sh\"]\n  }"
        } else {
            ""
        };
        let lifecycle = if include_lifecycle {
            ",\n  \"lifecycle\": {\n    \"Init\": [\"./lifecycle/init.sh\"],\n    \"Shutdown\": [\"./lifecycle/shutdown.sh\"]\n  }"
        } else {
            ""
        };
        fs::write(
            root.join(".claude-plugin").join("plugin.json"),
            format!(
                "{{\n  \"name\": \"{name}\",\n  \"version\": \"1.0.0\",\n  \"description\": \"runtime plugin fixture\"{hooks}{lifecycle}\n}}"
            ),
        )
        .expect("write plugin manifest");
    }
    #[test]
    fn defaults_to_repl_when_no_args() {
        let _guard = env_lock();
        let config_home = temp_dir().join("agentic-default");
        std::fs::create_dir_all(&config_home).expect("temp config");
        let original_config_home = std::env::var_os("CLAW_CONFIG_HOME");
        let original_agentic = std::env::var_os("CLAWIE_AGENTIC");
        std::env::set_var("CLAW_CONFIG_HOME", &config_home);
        std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE");
        std::env::remove_var("CLAWIE_AGENTIC");
        let parsed = parse_args(&[]).expect("args should parse");
        match original_config_home {
            Some(value) => std::env::set_var("CLAW_CONFIG_HOME", value),
            None => std::env::remove_var("CLAW_CONFIG_HOME"),
        }
        match original_agentic {
            Some(value) => std::env::set_var("CLAWIE_AGENTIC", value),
            None => std::env::remove_var("CLAWIE_AGENTIC"),
        }
        let _ = std::fs::remove_dir_all(config_home);
        assert_eq!(
            parsed,
            CliAction::Repl {
                model: DEFAULT_MODEL.to_string(),
                allowed_tools: None,
                permission_mode: PermissionMode::DangerFullAccess,
            }
        );
    }

    #[test]
    fn workspace_access_requires_explicit_approval() {
        assert!(super::workspace_access_response_allows("y"));
        assert!(super::workspace_access_response_allows(" YES \n"));
        assert!(!super::workspace_access_response_allows(""));
        assert!(!super::workspace_access_response_allows("no"));
        assert!(!super::workspace_access_response_allows("continue"));
    }

    #[test]
    fn workspace_access_card_uses_clawie_red_visual_language() {
        let rendered = super::format_workspace_access_card(Path::new("/tmp/clawie-project"), super::TerminalTheme::ClawieRed);
        let plain = strip_test_ansi(&rendered);

        assert!(rendered.contains("\x1b[38;5;203m"));
        assert!(plain.contains("CLAWIE · MAC ACCESS"));
        assert!(plain.contains("/tmp/clawie-project"));
        assert!(plain.contains("ACCESS"));
        assert!(plain.contains("across this Mac"));
        assert!(plain.contains("macOS privacy protections still apply"));
        assert!(plain.contains("Nothing starts until you approve."));
    }

    #[test]
    fn approved_workspace_access_clears_the_permission_screen() {
        let mut output = Vec::new();
        super::clear_workspace_access_screen(&mut output).expect("screen should clear");
        assert_eq!(output, b"\x1b[2J\x1b[H");
    }

    #[test]
    fn default_permission_mode_uses_project_config_when_env_is_unset() {
        let _guard = env_lock();
        let root = temp_dir();
        let cwd = root.join("project");
        let config_home = root.join("config-home");
        std::fs::create_dir_all(cwd.join(".claw")).expect("project config dir should exist");
        std::fs::create_dir_all(&config_home).expect("config home should exist");
        std::fs::write(
            cwd.join(".claw").join("settings.json"),
            r#"{"permissionMode":"acceptEdits"}"#,
        )
        .expect("project config should write");

        let original_config_home = std::env::var("CLAW_CONFIG_HOME").ok();
        let original_permission_mode = std::env::var("RUSTY_CLAUDE_PERMISSION_MODE").ok();
        std::env::set_var("CLAW_CONFIG_HOME", &config_home);
        std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE");

        let resolved = with_current_dir(&cwd, super::default_permission_mode);

        match original_config_home {
            Some(value) => std::env::set_var("CLAW_CONFIG_HOME", value),
            None => std::env::remove_var("CLAW_CONFIG_HOME"),
        }
        match original_permission_mode {
            Some(value) => std::env::set_var("RUSTY_CLAUDE_PERMISSION_MODE", value),
            None => std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE"),
        }
        std::fs::remove_dir_all(root).expect("temp config root should clean up");

        assert_eq!(resolved, PermissionMode::WorkspaceWrite);
    }

    #[test]
    fn env_permission_mode_overrides_project_config_default() {
        let _guard = env_lock();
        let root = temp_dir();
        let cwd = root.join("project");
        let config_home = root.join("config-home");
        std::fs::create_dir_all(cwd.join(".claw")).expect("project config dir should exist");
        std::fs::create_dir_all(&config_home).expect("config home should exist");
        std::fs::write(
            cwd.join(".claw").join("settings.json"),
            r#"{"permissionMode":"acceptEdits"}"#,
        )
        .expect("project config should write");

        let original_config_home = std::env::var("CLAW_CONFIG_HOME").ok();
        let original_permission_mode = std::env::var("RUSTY_CLAUDE_PERMISSION_MODE").ok();
        std::env::set_var("CLAW_CONFIG_HOME", &config_home);
        std::env::set_var("RUSTY_CLAUDE_PERMISSION_MODE", "read-only");

        let resolved = with_current_dir(&cwd, super::default_permission_mode);

        match original_config_home {
            Some(value) => std::env::set_var("CLAW_CONFIG_HOME", value),
            None => std::env::remove_var("CLAW_CONFIG_HOME"),
        }
        match original_permission_mode {
            Some(value) => std::env::set_var("RUSTY_CLAUDE_PERMISSION_MODE", value),
            None => std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE"),
        }
        std::fs::remove_dir_all(root).expect("temp config root should clean up");

        assert_eq!(resolved, PermissionMode::ReadOnly);
    }

    #[test]
    fn default_model_resolves_configured_model_list_alias() {
        let _guard = env_lock();
        let root = temp_dir();
        let cwd = root.join("project");
        let config_home = root.join("config-home");
        std::fs::create_dir_all(cwd.join(".claw")).expect("project config dir should exist");
        std::fs::create_dir_all(&config_home).expect("config home should exist");
        std::fs::write(
            cwd.join(".claw").join("settings.json"),
            r#"{
              "provider": "openai",
              "model": "primary",
              "model_list": [
                {"model_name": "primary", "model": "openai/gpt-4.1-mini"}
              ]
            }"#,
        )
        .expect("project config should write");

        let original_config_home = std::env::var("CLAW_CONFIG_HOME").ok();
        std::env::set_var("CLAW_CONFIG_HOME", &config_home);
        let resolved = with_current_dir(&cwd, super::default_model_for_current_dir);
        match original_config_home {
            Some(value) => std::env::set_var("CLAW_CONFIG_HOME", value),
            None => std::env::remove_var("CLAW_CONFIG_HOME"),
        }
        std::fs::remove_dir_all(root).expect("temp config root should clean up");

        assert_eq!(resolved, "gpt-4.1-mini");
    }

    #[test]
    fn terminal_model_setting_round_trips_through_shared_webui_config() {
        let _guard = env_lock();

        super::persist_shared_model_setting("claude-sonnet-4-6")
            .expect("shared model should persist");

        assert_eq!(
            super::shared_model_setting().as_deref(),
            Some("claude-sonnet-4-6")
        );
        let settings = std::fs::read_to_string(
            runtime::default_config_home().join("settings.json"),
        )
        .expect("shared settings should exist");
        assert!(settings.contains("\"model\": \"claude-sonnet-4-6\""));
    }

    #[test]
    fn parses_prompt_subcommand() {
        let _guard = env_lock();
        std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE");
        let args = vec![
            "prompt".to_string(),
            "hello".to_string(),
            "world".to_string(),
        ];
        assert_eq!(
            parse_args(&args).expect("args should parse"),
            CliAction::Prompt {
                prompt: "hello world".to_string(),
                model: DEFAULT_MODEL.to_string(),
                output_format: CliOutputFormat::Text,
                allowed_tools: None,
                permission_mode: PermissionMode::DangerFullAccess,
            }
        );
    }

    #[test]
    fn parses_bare_prompt_and_json_output_flag() {
        let _guard = env_lock();
        std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE");
        let args = vec![
            "--output-format=json".to_string(),
            "--model".to_string(),
            "claude-opus".to_string(),
            "explain".to_string(),
            "this".to_string(),
        ];
        assert_eq!(
            parse_args(&args).expect("args should parse"),
            CliAction::Prompt {
                prompt: "explain this".to_string(),
                model: "claude-opus".to_string(),
                output_format: CliOutputFormat::Json,
                allowed_tools: None,
                permission_mode: PermissionMode::DangerFullAccess,
            }
        );
    }

    #[test]
    fn resolves_model_aliases_in_args() {
        let _guard = env_lock();
        std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE");
        let args = vec![
            "--model".to_string(),
            "opus".to_string(),
            "explain".to_string(),
            "this".to_string(),
        ];
        assert_eq!(
            parse_args(&args).expect("args should parse"),
            CliAction::Prompt {
                prompt: "explain this".to_string(),
                model: "claude-opus-4-6".to_string(),
                output_format: CliOutputFormat::Text,
                allowed_tools: None,
                permission_mode: PermissionMode::DangerFullAccess,
            }
        );
    }

    #[test]
    fn resolves_known_model_aliases() {
        assert_eq!(resolve_model_alias("opus"), "claude-opus-4-6");
        assert_eq!(resolve_model_alias("sonnet"), "claude-sonnet-4-6");
        assert_eq!(resolve_model_alias("haiku"), "claude-haiku-4-5-20251213");
        assert_eq!(resolve_model_alias("claude-opus"), "claude-opus");
    }

    #[test]
    fn parses_version_flags_without_initializing_prompt_mode() {
        assert_eq!(
            parse_args(&["--version".to_string()]).expect("args should parse"),
            CliAction::Version
        );
        assert_eq!(
            parse_args(&["-V".to_string()]).expect("args should parse"),
            CliAction::Version
        );
    }

    #[test]
    fn parses_permission_mode_flag() {
        let _guard = env_lock();
        let args = vec!["--permission-mode=read-only".to_string()];
        assert_eq!(
            parse_args(&args).expect("args should parse"),
            CliAction::Repl {
                model: DEFAULT_MODEL.to_string(),
                allowed_tools: None,
                permission_mode: PermissionMode::ReadOnly,
            }
        );
    }

    #[test]
    fn parses_theme_flag() {
        let _guard = env_lock();
        set_active_terminal_theme(TerminalTheme::Emoji);
        let args = vec!["--theme=chrome".to_string()];
        assert_eq!(
            parse_args(&args).expect("args should parse"),
            CliAction::Repl {
                model: DEFAULT_MODEL.to_string(),
                allowed_tools: None,
                permission_mode: PermissionMode::DangerFullAccess,
            }
        );
        assert_eq!(active_terminal_theme(), TerminalTheme::Chrome);
        set_active_terminal_theme(TerminalTheme::Emoji);
    }

    #[test]
    fn parses_allowed_tools_flags_with_aliases_and_lists() {
        let _guard = env_lock();
        std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE");
        let args = vec![
            "--allowedTools".to_string(),
            "read,glob".to_string(),
            "--allowed-tools=write_file".to_string(),
        ];
        assert_eq!(
            parse_args(&args).expect("args should parse"),
            CliAction::Repl {
                model: DEFAULT_MODEL.to_string(),
                allowed_tools: Some(
                    ["glob_search", "read_file", "write_file"]
                        .into_iter()
                        .map(str::to_string)
                        .collect()
                ),
                permission_mode: PermissionMode::DangerFullAccess,
            }
        );
    }

    #[test]
    fn rejects_unknown_allowed_tools() {
        let error = parse_args(&["--allowedTools".to_string(), "teleport".to_string()])
            .expect_err("tool should be rejected");
        assert!(error.contains("unsupported tool in --allowedTools: teleport"));
    }

    #[test]
    fn parses_system_prompt_options() {
        let args = vec![
            "system-prompt".to_string(),
            "--cwd".to_string(),
            "/tmp/project".to_string(),
            "--date".to_string(),
            "2026-04-01".to_string(),
        ];
        assert_eq!(
            parse_args(&args).expect("args should parse"),
            CliAction::PrintSystemPrompt {
                cwd: PathBuf::from("/tmp/project"),
                date: "2026-04-01".to_string(),
            }
        );
    }

    #[test]
    fn parses_login_and_logout_subcommands() {
        assert_eq!(
            parse_args(&["login".to_string()]).expect("login should parse"),
            CliAction::Login
        );
        assert_eq!(
            parse_args(&["logout".to_string()]).expect("logout should parse"),
            CliAction::Logout
        );
        assert_eq!(
            parse_args(&["/logout".to_string()]).expect("/logout should parse"),
            CliAction::Logout
        );
        assert_eq!(
            parse_args(&["init".to_string()]).expect("init should parse"),
            CliAction::Init
        );
        assert_eq!(
            parse_args(&["agents".to_string()]).expect("agents should parse"),
            CliAction::Agents { args: None }
        );
        assert_eq!(
            parse_args(&["mcp".to_string()]).expect("mcp should parse"),
            CliAction::Mcp { args: None }
        );
        assert_eq!(
            parse_args(&["skills".to_string()]).expect("skills should parse"),
            CliAction::Skills { args: None }
        );
        assert_eq!(
            parse_args(&["skill".to_string()]).expect("skill should parse"),
            CliAction::Skills { args: None }
        );
        assert_eq!(
            parse_args(&["experimental".to_string(), "on".to_string()])
                .expect("experimental should parse"),
            CliAction::Experimental {
                mode: Some("on".to_string())
            }
        );
        assert_eq!(
            parse_args(&["agents".to_string(), "--help".to_string()])
                .expect("agents help should parse"),
            CliAction::Agents {
                args: Some("--help".to_string())
            }
        );
    }

    #[test]
    fn parses_single_word_command_aliases_without_falling_back_to_prompt_mode() {
        let _guard = env_lock();
        std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE");
        assert_eq!(
            parse_args(&["help".to_string()]).expect("help should parse"),
            CliAction::Help
        );
        assert_eq!(
            parse_args(&["version".to_string()]).expect("version should parse"),
            CliAction::Version
        );
        assert_eq!(
            parse_args(&["status".to_string()]).expect("status should parse"),
            CliAction::Status {
                model: DEFAULT_MODEL.to_string(),
                permission_mode: PermissionMode::DangerFullAccess,
            }
        );
        assert_eq!(
            parse_args(&["sandbox".to_string()]).expect("sandbox should parse"),
            CliAction::Sandbox
        );
        assert_eq!(
            parse_args(&["experimental".to_string()]).expect("experimental should parse"),
            CliAction::Experimental { mode: None }
        );
    }

    #[test]
    fn single_word_slash_command_names_return_guidance_instead_of_hitting_prompt_mode() {
        let error = parse_args(&["cost".to_string()]).expect_err("cost should return guidance");
        assert!(error.contains("slash command"));
        assert!(error.contains("/cost"));
    }

    #[test]
    fn multi_word_prompt_still_uses_shorthand_prompt_mode() {
        let _guard = env_lock();
        std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE");
        assert_eq!(
            parse_args(&["help".to_string(), "me".to_string(), "debug".to_string()])
                .expect("prompt shorthand should still work"),
            CliAction::Prompt {
                prompt: "help me debug".to_string(),
                model: DEFAULT_MODEL.to_string(),
                output_format: CliOutputFormat::Text,
                allowed_tools: None,
                permission_mode: PermissionMode::DangerFullAccess,
            }
        );
    }

    #[test]
    fn parses_direct_agents_mcp_skills_and_status_slash_commands() {
        let _guard = env_lock();
        std::env::remove_var("RUSTY_CLAUDE_PERMISSION_MODE");
        assert_eq!(
            parse_args(&["/agents".to_string()]).expect("/agents should parse"),
            CliAction::Agents { args: None }
        );
        assert_eq!(
            parse_args(&["/mcp".to_string(), "show".to_string(), "demo".to_string()])
                .expect("/mcp show demo should parse"),
            CliAction::Mcp {
                args: Some("show demo".to_string())
            }
        );
        assert_eq!(
            parse_args(&["/skills".to_string()]).expect("/skills should parse"),
            CliAction::Skills { args: None }
        );
        assert_eq!(
            parse_args(&["/theme".to_string(), "chrome".to_string()]).expect("/theme should parse"),
            CliAction::Theme {
                name: Some("chrome".to_string())
            }
        );
        assert_eq!(
            parse_args(&[
                "/skill".to_string(),
                "add".to_string(),
                "creative".to_string(),
                "::".to_string(),
                "Use".to_string(),
                "stronger".to_string(),
                "visuals".to_string()
            ])
            .expect("/skill add should parse"),
            CliAction::Skills {
                args: Some("add creative :: Use stronger visuals".to_string())
            }
        );
        assert_eq!(
            parse_args(&["/skills".to_string(), "help".to_string()])
                .expect("/skills help should parse"),
            CliAction::Skills {
                args: Some("help".to_string())
            }
        );
        assert_eq!(
            parse_args(&[
                "/skills".to_string(),
                "install".to_string(),
                "./fixtures/help-skill".to_string(),
            ])
            .expect("/skills install should parse"),
            CliAction::Skills {
                args: Some("install ./fixtures/help-skill".to_string())
            }
        );
        let status = parse_args(&["/status".to_string()]).expect("/status should parse");
        assert_eq!(
            status,
            CliAction::Status {
                model: DEFAULT_MODEL.to_string(),
                permission_mode: PermissionMode::DangerFullAccess,
            }
        );
    }

    #[test]
    fn direct_slash_commands_surface_shared_validation_errors() {
        let compact_error = parse_args(&["/compact".to_string(), "now".to_string()])
            .expect_err("invalid /compact shape should be rejected");
        assert!(compact_error.contains("Unexpected arguments for /compact."));
        assert!(compact_error.contains("Usage            /compact"));

        let plugins_error = parse_args(&[
            "/plugins".to_string(),
            "list".to_string(),
            "extra".to_string(),
        ])
        .expect_err("invalid /plugins list shape should be rejected");
        assert!(plugins_error.contains("Usage: /plugin list"));
        assert!(plugins_error.contains("Aliases          /plugins, /marketplace"));
    }

    #[test]
    fn formats_unknown_slash_command_with_suggestions() {
        let report = format_unknown_slash_command_message("statsu");
        assert!(report.contains("unknown slash command: /statsu"));
        assert!(report.contains("Did you mean"));
        assert!(report.contains("Use /help"));
    }

    #[test]
    fn parses_resume_flag_with_slash_command() {
        let args = vec![
            "--resume".to_string(),
            "session.jsonl".to_string(),
            "/compact".to_string(),
        ];
        assert_eq!(
            parse_args(&args).expect("args should parse"),
            CliAction::ResumeSession {
                session_path: PathBuf::from("session.jsonl"),
                commands: vec!["/compact".to_string()],
            }
        );
    }

    #[test]
    fn parses_resume_flag_without_path_as_latest_session() {
        assert_eq!(
            parse_args(&["--resume".to_string()]).expect("args should parse"),
            CliAction::ResumeSession {
                session_path: PathBuf::from("latest"),
                commands: vec![],
            }
        );
        assert_eq!(
            parse_args(&["--resume".to_string(), "/status".to_string()])
                .expect("resume shortcut should parse"),
            CliAction::ResumeSession {
                session_path: PathBuf::from("latest"),
                commands: vec!["/status".to_string()],
            }
        );
    }

    #[test]
    fn parses_resume_flag_with_multiple_slash_commands() {
        let args = vec![
            "--resume".to_string(),
            "session.jsonl".to_string(),
            "/status".to_string(),
            "/compact".to_string(),
            "/cost".to_string(),
        ];
        assert_eq!(
            parse_args(&args).expect("args should parse"),
            CliAction::ResumeSession {
                session_path: PathBuf::from("session.jsonl"),
                commands: vec![
                    "/status".to_string(),
                    "/compact".to_string(),
                    "/cost".to_string(),
                ],
            }
        );
    }

    #[test]
    fn rejects_unknown_options_with_helpful_guidance() {
        let error = parse_args(&["--resum".to_string()]).expect_err("unknown option should fail");
        assert!(error.contains("unknown option: --resum"));
        assert!(error.contains("Did you mean --resume?"));
        assert!(error.contains("claw --help"));
    }

    #[test]
    fn parses_resume_flag_with_slash_command_arguments() {
        let args = vec![
            "--resume".to_string(),
            "session.jsonl".to_string(),
            "/export".to_string(),
            "notes.txt".to_string(),
            "/clear".to_string(),
            "--confirm".to_string(),
        ];
        assert_eq!(
            parse_args(&args).expect("args should parse"),
            CliAction::ResumeSession {
                session_path: PathBuf::from("session.jsonl"),
                commands: vec![
                    "/export notes.txt".to_string(),
                    "/clear --confirm".to_string(),
                ],
            }
        );
    }

    #[test]
    fn parses_resume_flag_with_absolute_export_path() {
        let args = vec![
            "--resume".to_string(),
            "session.jsonl".to_string(),
            "/export".to_string(),
            "/tmp/notes.txt".to_string(),
            "/status".to_string(),
        ];
        assert_eq!(
            parse_args(&args).expect("args should parse"),
            CliAction::ResumeSession {
                session_path: PathBuf::from("session.jsonl"),
                commands: vec!["/export /tmp/notes.txt".to_string(), "/status".to_string()],
            }
        );
    }

    #[test]
    fn filtered_tool_specs_respect_allowlist() {
        let allowed = ["read_file", "grep_search"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let filtered = filter_tool_specs(&GlobalToolRegistry::builtin(), Some(&allowed));
        let names = filtered
            .into_iter()
            .map(|spec| spec.name)
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["read_file", "grep_search"]);
    }

    #[test]
    fn filtered_tool_specs_include_plugin_tools() {
        let filtered = filter_tool_specs(&registry_with_plugin_tool(), None);
        let names = filtered
            .into_iter()
            .map(|definition| definition.name)
            .collect::<Vec<_>>();
        assert!(names.contains(&"bash".to_string()));
        assert!(names.contains(&"plugin_echo".to_string()));
    }

    #[test]
    fn permission_policy_uses_plugin_tool_permissions() {
        let feature_config = runtime::RuntimeFeatureConfig::default();
        let policy = permission_policy(
            PermissionMode::ReadOnly,
            &feature_config,
            &registry_with_plugin_tool(),
        )
        .expect("permission policy should build");
        let required = policy.required_mode_for("plugin_echo");
        assert_eq!(required, PermissionMode::WorkspaceWrite);
    }

    #[test]
    fn shared_help_uses_resume_annotation_copy() {
        let help = commands::render_slash_command_help();
        assert!(help.contains("Slash commands"));
        assert!(help.contains("works with --resume SESSION.jsonl"));
    }

    #[test]
    fn repl_help_includes_shared_commands_and_exit() {
        let help = render_repl_help();
        assert!(help.contains("REPL"));
        assert!(help.contains("/help"));
        assert!(help.contains("Complete commands, modes, and recent sessions"));
        assert!(help.contains("/status"));
        assert!(help.contains("/sandbox"));
        assert!(help.contains("/providers"));
        assert!(help.contains("/model [model]"));
        assert!(help.contains("/permissions [read-only|workspace-write|danger-full-access]"));
        assert!(help.contains("/experimental [status|on|off]"));
        assert!(help.contains("/clear [--confirm]"));
        assert!(help.contains("/cost"));
        assert!(help.contains("/resume <session-path>"));
        assert!(help.contains("/config [env|hooks|model|provider|plugins]"));
        assert!(help.contains("/mcp [list|show <server>|help]"));
        assert!(help.contains("/memory"));
        assert!(help.contains("/init"));
        assert!(help.contains("/diff"));
        assert!(help.contains("/version"));
        assert!(help.contains("/export [file]"));
        assert!(help.contains("/session [list|switch <session-id>|fork [branch-name]]"));
        assert!(help.contains(
            "/plugin [list|install <path>|enable <name>|disable <name>|uninstall <id>|update <id>]"
        ));
        assert!(help.contains("aliases: /plugins, /marketplace"));
        assert!(help.contains("/agents"));
        assert!(help.contains("/skills"));
        assert!(help.contains("/theme [clawie1|chrome|classic]"));
        assert!(help.contains("/plan [show|clear|<goal>]"));
        assert!(help.contains("/copy [last|all|code]"));
        assert!(help.contains("/team [init|spawn|assign|run|status|context|ready|merge|help]"));
        assert!(help.contains("/chat"));
        assert!(help.contains("/exit"));
        assert!(!help.contains("/doctor"));
        assert!(!help.contains("/run <command>"));
        assert!(help.contains("Auto-save            ~/.claw/sessions/<session-id>.jsonl"));
        assert!(help.contains("Resume latest        /resume latest"));
    }

    #[test]
    fn every_command_shown_in_the_repl_picker_has_an_execution_path() {
        let required_argument_commands = ["teleport", "resume", "steer", "follow-up", "btw"];
        for name in REPL_AVAILABLE_SLASH_COMMANDS {
            let spec = commands::slash_command_specs()
                .iter()
                .find(|spec| spec.name == *name)
                .unwrap_or_else(|| panic!("missing slash command spec for /{name}"));
            let parsed = SlashCommand::parse(&format!("/{}", spec.name));
            match parsed {
                Ok(Some(SlashCommand::Unknown(value))) => {
                    panic!("/{value} is listed but has no parser or execution path")
                }
                Ok(Some(_)) => {}
                Err(_) if required_argument_commands.contains(name) => {}
                Err(error) => panic!("/{name} is listed but fails immediately: {error}"),
                Ok(None) => panic!("/{name} is listed but is not parsed as a slash command"),
            }
        }
    }

    #[test]
    fn completion_candidates_include_workflow_shortcuts_and_dynamic_sessions() {
        let _guard = env_lock();
        let root = temp_dir();
        let cwd = root.join("project");
        let config_home = root.join("config-home");
        std::fs::create_dir_all(&cwd).expect("project dir should exist");
        std::fs::create_dir_all(&config_home).expect("config home should exist");
        let original_provider = std::env::var("CLAW_PROVIDER").ok();
        let original_legacy_provider = std::env::var("CLAW_PROVIDER_PREFERENCE").ok();
        let original_config_home = std::env::var("CLAW_CONFIG_HOME").ok();
        std::env::remove_var("CLAW_PROVIDER");
        std::env::remove_var("CLAW_PROVIDER_PREFERENCE");
        std::env::set_var("CLAW_CONFIG_HOME", &config_home);
        let inferred_provider =
            with_current_dir(&cwd, || crate::active_completion_provider("sonnet", None));
        let completions = with_current_dir(&cwd, || {
            slash_command_completion_candidates_with_sessions(
                "sonnet",
                Some("session-current"),
                vec!["session-old".to_string()],
            )
        });
        match original_provider {
            Some(value) => std::env::set_var("CLAW_PROVIDER", value),
            None => std::env::remove_var("CLAW_PROVIDER"),
        }
        match original_legacy_provider {
            Some(value) => std::env::set_var("CLAW_PROVIDER_PREFERENCE", value),
            None => std::env::remove_var("CLAW_PROVIDER_PREFERENCE"),
        }
        match original_config_home {
            Some(value) => std::env::set_var("CLAW_CONFIG_HOME", value),
            None => std::env::remove_var("CLAW_CONFIG_HOME"),
        }
        std::fs::remove_dir_all(root).expect("temp config root should clean up");

        assert_eq!(inferred_provider.as_deref(), Some("anthropic"));
        assert!(completions.contains(&"/model claude-sonnet-4-6".to_string()));
        assert!(!completions.contains(&"/model gpt-4.1".to_string()));
        assert!(!completions.contains(&"/model grok-3".to_string()));
        assert!(completions.contains(&"/providers".to_string()));
        assert!(completions.contains(&"/permissions workspace-write".to_string()));
        assert!(completions.contains(&"/theme clawie1".to_string()));
        assert!(completions.contains(&"/theme chrome".to_string()));
        assert!(completions.contains(&"/theme classic".to_string()));
        assert!(completions.contains(&"/experimental on".to_string()));
        assert!(completions.contains(&"/session list".to_string()));
        assert!(completions.contains(&"/session switch session-current".to_string()));
        assert!(completions.contains(&"/resume session-old".to_string()));
        assert!(completions.contains(&"/mcp list".to_string()));
        assert!(completions.contains(&"/ultraplan ".to_string()));
        assert!(!completions.contains(&"/doctor".to_string()));
        assert!(!completions.contains(&"/run".to_string()));
    }

    #[test]
    fn model_completion_candidates_follow_selected_provider() {
        let _guard = env_lock();
        let root = temp_dir();
        let cwd = root.join("project");
        let config_home = root.join("config-home");
        std::fs::create_dir_all(cwd.join(".claw")).expect("project config dir should exist");
        std::fs::create_dir_all(&config_home).expect("config home should exist");
        std::fs::write(
            cwd.join(".claw").join("settings.json"),
            r#"{"provider":"openai","model":"gpt-4.1"}"#,
        )
        .expect("project config should write");

        let original_config_home = std::env::var("CLAW_CONFIG_HOME").ok();
        std::env::set_var("CLAW_CONFIG_HOME", &config_home);
        let completions = with_current_dir(&cwd, || {
            slash_command_completion_candidates_with_sessions("gpt-4.1", None, Vec::new())
        });
        match original_config_home {
            Some(value) => std::env::set_var("CLAW_CONFIG_HOME", value),
            None => std::env::remove_var("CLAW_CONFIG_HOME"),
        }
        std::fs::remove_dir_all(root).expect("temp config root should clean up");

        assert!(completions.contains(&"/model gpt-4.1".to_string()));
        assert!(completions.contains(&"/model gpt-4.1-mini".to_string()));
        assert!(!completions.contains(&"/model claude-sonnet-4-6".to_string()));
        assert!(!completions.contains(&"/model grok-3".to_string()));
    }

    #[test]
    fn model_completion_candidates_follow_codex_provider() {
        let _guard = env_lock();
        let root = temp_dir();
        let cwd = root.join("project");
        let config_home = root.join("config-home");
        std::fs::create_dir_all(cwd.join(".claw")).expect("project config dir should exist");
        std::fs::create_dir_all(&config_home).expect("config home should exist");
        std::fs::write(
            cwd.join(".claw").join("settings.json"),
            r#"{"provider":"codex","model":"codex"}"#,
        )
        .expect("project config should write");

        let original_config_home = std::env::var("CLAW_CONFIG_HOME").ok();
        std::env::set_var("CLAW_CONFIG_HOME", &config_home);
        let completions = with_current_dir(&cwd, || {
            slash_command_completion_candidates_with_sessions("codex", None, Vec::new())
        });
        match original_config_home {
            Some(value) => std::env::set_var("CLAW_CONFIG_HOME", value),
            None => std::env::remove_var("CLAW_CONFIG_HOME"),
        }
        std::fs::remove_dir_all(root).expect("temp config root should clean up");

        assert!(completions.contains(&"/model codex".to_string()));
        assert!(!completions.contains(&"/model gpt-4.1".to_string()));
        assert!(!completions.contains(&"/model claude-sonnet-4-6".to_string()));
    }

    #[test]
    fn completion_candidates_include_configured_model_list_entries() {
        let _guard = env_lock();
        let root = temp_dir();
        let cwd = root.join("project");
        let config_home = root.join("config-home");
        std::fs::create_dir_all(cwd.join(".claw")).expect("project config dir should exist");
        std::fs::create_dir_all(&config_home).expect("config home should exist");
        std::fs::write(
            cwd.join(".claw").join("settings.json"),
            r#"{"modelList":[{"modelName":"primary","model":"openai/gpt-4.1-mini"}]}"#,
        )
        .expect("project config should write");

        let original_config_home = std::env::var("CLAW_CONFIG_HOME").ok();
        std::env::set_var("CLAW_CONFIG_HOME", &config_home);
        let completions = with_current_dir(&cwd, || {
            slash_command_completion_candidates_with_sessions("primary", None, Vec::new())
        });
        match original_config_home {
            Some(value) => std::env::set_var("CLAW_CONFIG_HOME", value),
            None => std::env::remove_var("CLAW_CONFIG_HOME"),
        }
        std::fs::remove_dir_all(root).expect("temp config root should clean up");

        assert!(completions.contains(&"/model primary".to_string()));
        assert!(completions.contains(&"/model openai/gpt-4.1-mini".to_string()));
    }

    #[test]
    fn startup_banner_mentions_workflow_completions() {
        let _guard = env_lock();
        // Inject dummy credentials so LiveCli can construct without real provider keys.
        std::env::set_var("ANTHROPIC_API_KEY", "test-dummy-key-for-banner-test");
        std::env::set_var("OPENAI_API_KEY", "test-dummy-key-for-banner-test");
        let root = temp_dir();
        fs::create_dir_all(&root).expect("root dir");

        let banner = with_current_dir(&root, || {
            LiveCli::new(
                "claude-sonnet-4-6".to_string(),
                true,
                None,
                PermissionMode::DangerFullAccess,
            )
            .expect("cli should initialize")
            .startup_banner()
        });

        assert!(banner.contains("CLAWIE"));
        assert!(banner.contains("/help"));
        assert!(banner.contains("tab"));
        assert!(banner.contains("shift+enter"));
        assert!(!banner.contains("Model        "));
        assert!(!banner.contains("Theme        "));
        assert!(banner.contains("Permissions"));
        assert!(banner.contains("danger-full-access"));
        assert!(banner.contains("Workspace"));

        fs::remove_dir_all(root).expect("cleanup temp dir");
        std::env::remove_var("ANTHROPIC_API_KEY");
        std::env::remove_var("OPENAI_API_KEY");
    }

    #[test]
    fn resume_supported_command_list_matches_expected_surface() {
        let names = resume_supported_slash_commands()
            .into_iter()
            .map(|spec| spec.name)
            .collect::<Vec<_>>();
        // Now with 135+ slash commands, verify minimum resume support
        assert!(
            names.len() >= 39,
            "expected at least 39 resume-supported commands, got {}",
            names.len()
        );
        // Verify key resume commands still exist
        assert!(names.contains(&"help"));
        assert!(names.contains(&"status"));
        assert!(names.contains(&"compact"));
    }

    #[test]
    fn resume_report_uses_sectioned_layout() {
        let report = format_resume_report("session.jsonl", 14, 6);
        assert!(report.contains("Session resumed"));
        assert!(report.contains("Session file     session.jsonl"));
        assert!(report.contains("Messages         14"));
        assert!(report.contains("Turns            6"));
    }

    #[test]
    fn compact_report_uses_structured_output() {
        let compacted = format_compact_report(8, 5, false);
        assert!(compacted.contains("Compact"));
        assert!(compacted.contains("Result           compacted"));
        assert!(compacted.contains("Messages removed 8"));
        let skipped = format_compact_report(0, 3, true);
        assert!(skipped.contains("Result           skipped"));
    }

    #[test]
    fn context_pressure_suggests_compact_before_the_session_limit() {
        assert!(format_compact_suggestion("gpt-4.1", 79_999).is_none());
        let suggestion = format_compact_suggestion("gpt-4.1", 80_000)
            .expect("80 percent of the working context should suggest compaction");
        assert!(suggestion.contains("/compact"));
        assert!(suggestion.contains("same session"));
    }

    #[test]
    fn cost_report_uses_sectioned_layout() {
        let report = format_cost_report(runtime::TokenUsage {
            input_tokens: 20,
            output_tokens: 8,
            cache_creation_input_tokens: 3,
            cache_read_input_tokens: 1,
        });
        assert!(report.contains("Cost"));
        assert!(report.contains("Input tokens     20"));
        assert!(report.contains("Output tokens    8"));
        assert!(report.contains("Cache create     3"));
        assert!(report.contains("Cache read       1"));
        assert!(report.contains("Total tokens     32"));
    }

    #[test]
    fn permissions_report_uses_sectioned_layout() {
        let report = format_permissions_report("workspace-write");
        assert!(report.contains("Permissions"));
        assert!(report.contains("Active mode      workspace-write"));
        assert!(report.contains("Modes"));
        assert!(report.contains("read-only          ○ available Read/search tools only"));
        assert!(report.contains("workspace-write    ● current   Edit files inside the workspace"));
        assert!(report.contains("danger-full-access ○ available Unrestricted tool access"));
    }

    #[test]
    fn permissions_switch_report_is_structured() {
        let report = format_permissions_switch_report("read-only", "workspace-write");
        assert!(report.contains("Permissions updated"));
        assert!(report.contains("Result           mode switched"));
        assert!(report.contains("Previous mode    read-only"));
        assert!(report.contains("Active mode      workspace-write"));
        assert!(report.contains("Applies to       subsequent tool calls"));
    }

    #[test]
    fn theme_report_lists_three_designs() {
        let report = format_theme_report(TerminalTheme::Chrome);
        assert!(report.contains("Theme"));
        assert!(report.contains("Active design    chrome"));
        assert!(report.contains("clawie1    ○ available orange accent without emoji status markers"));
        assert!(report.contains("chrome     ● current   grey, silver and white"));
        assert!(report.contains("classic    ○ available orange accent with emoji status markers"));
    }

    #[test]
    fn theme_switch_report_is_structured() {
        let report = format_theme_switch_report(TerminalTheme::Emoji, TerminalTheme::Classic);
        assert!(report.contains("Theme updated"));
        assert!(report.contains("Previous theme   clawie1"));
        assert!(report.contains("Active theme     classic"));
        assert!(report.contains("Applies to       new output in this session"));
    }

    #[test]
    fn init_help_mentions_direct_subcommand() {
        let mut help = Vec::new();
        print_help_to(&mut help).expect("help should render");
        let help = String::from_utf8(help).expect("help should be utf8");
        assert!(help.contains("claw help"));
        assert!(help.contains("claw version"));
        assert!(help.contains("claw status"));
        assert!(help.contains("claw sandbox"));
        assert!(help.contains("claw experimental [status|on|off]"));
        assert!(help.contains("claw init"));
        assert!(help.contains("claw agents"));
        assert!(help.contains("claw mcp"));
        assert!(help.contains("claw skills"));
        assert!(help.contains("claw /skills"));
    }

    #[test]
    fn model_report_uses_sectioned_layout() {
        let report = format_model_report("claude-sonnet", 12, 4);
        assert!(report.contains("Model"));
        assert!(report.contains("Current model    claude-sonnet"));
        assert!(report.contains("Session messages 12"));
        assert!(report.contains("Model switching is disabled in Clawie"));
    }

    #[test]
    fn model_switch_report_preserves_context_summary() {
        let report = format_model_switch_report("claude-sonnet", "claude-opus", 9);
        assert!(report.contains("Model updated"));
        assert!(report.contains("Previous         claude-sonnet"));
        assert!(report.contains("Current          claude-opus"));
        assert!(report.contains("Preserved msgs   9"));
    }

    #[test]
    fn providers_report_lists_openai_and_anthropic_setup() {
        let report = format_providers_report();
        assert!(report.contains("Anthropic"));
        assert!(report.contains("OpenAI"));
        assert!(report.contains("ANTHROPIC_API_KEY"));
        assert!(report.contains("OPENAI_API_KEY"));
        assert!(report.contains("/model <name>"));
        assert!(report.contains("Context"));
        assert!(report.contains("Thinking"));
    }

    #[test]
    fn structured_reply_renders_plain_text_as_vertical_stack() {
        let renderer = TerminalRenderer::new();
        let mut output = Vec::new();
        let mut header_written = false;

        write_structured_reply(
            &mut output,
            &renderer,
            "Hello!\n\nHow can I help you debug this?",
            &mut header_written,
        )
        .expect("reply should render");

        let raw = String::from_utf8(output).expect("utf8");
        // Raw-mode safe line endings: every logical line must end with CRLF.
        assert!(
            raw.contains("\r\n"),
            "expected CRLF line endings to avoid staircase indent, got: {raw:?}"
        );
        let rendered = strip_test_ansi(&raw).replace('\r', "");
        assert!(rendered.contains("clawie"));
        assert!(rendered.contains("Hello!"));
        assert!(rendered.contains("How can I help"));
        assert!(
            rendered.contains("• Hello") || rendered.lines().any(|line| line.contains("Hello")),
            "expected vertical structure, got:\n{rendered}"
        );

        // Prove no staircase: every non-empty content line starts with exactly 2 spaces.
        for line in rendered.lines().filter(|l| !l.trim().is_empty()) {
            assert!(
                line.starts_with("  "),
                "expected 2-space indent, got: {line:?}"
            );
            let after = &line[2..];
            let lead = after.len() - after.trim_start().len();
            assert_eq!(
                lead, 0,
                "staircase indent after outer pad: {line:?}"
            );
        }
    }

    #[test]
    fn codex_cli_exec_inherits_workspace_write_permission_mode() {
        let client =
            CodexCliRuntimeClient::new("codex".to_string(), false, PermissionMode::WorkspaceWrite);
        let command = client.exec_command(
            Path::new("/tmp/clawie-project"),
            Path::new("/tmp/clawie-codex-output.txt"),
            &[],
        );
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>();

        let sandbox_index = args
            .iter()
            .position(|arg| arg == "--sandbox")
            .expect("codex exec should set a sandbox mode");
        assert_eq!(
            args.get(sandbox_index + 1).map(String::as_str),
            Some("workspace-write")
        );
    }

    #[test]
    fn codex_cli_exec_adds_user_mentioned_absolute_directories() {
        let root = temp_dir();
        let cwd = root.join("project");
        let downloads = root.join("Downloads");
        std::fs::create_dir_all(&cwd).expect("project dir should exist");
        std::fs::create_dir_all(&downloads).expect("downloads dir should exist");
        let request = ApiRequest {
            system_prompt: Vec::new(),
            messages: vec![ConversationMessage::user_text(format!(
                "create a landing page in {}",
                downloads.display()
            ))],
        };
        let add_dirs = CodexCliRuntimeClient::add_dirs_for_request(&request, &cwd);
        let client =
            CodexCliRuntimeClient::new("codex".to_string(), false, PermissionMode::WorkspaceWrite);
        let command = client.exec_command(&cwd, &root.join("clawie-codex-output.txt"), &add_dirs);
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>();

        let add_dir_index = args
            .iter()
            .position(|arg| arg == "--add-dir")
            .expect("codex exec should add the user-mentioned directory");
        assert_eq!(
            args.get(add_dir_index + 1).map(String::as_str),
            Some(downloads.to_string_lossy().as_ref())
        );

        std::fs::remove_dir_all(root).expect("temp root should clean up");
    }

    #[test]
    fn model_list_can_route_a_cli_command_as_an_api_adapter() {
        let _guard = env_lock();
        let root = temp_dir();
        let cwd = root.join("project");
        let config_home = root.join("config-home");
        std::fs::create_dir_all(cwd.join(".claw")).expect("project config dir should exist");
        std::fs::create_dir_all(&config_home).expect("config home should exist");
        std::fs::write(
            cwd.join(".claw").join("settings.json"),
            r#"{
              "provider": "cli",
              "model": "local-agent",
              "modelList": [
                {
                  "modelName": "local-agent",
                  "model": "local-model",
                  "provider": "cli",
                  "connectMode": "cli",
                  "api": "fake-ai-cli",
                  "input": ["run", "--model", "{model}", "-"]
                }
              ]
            }"#,
        )
        .expect("project config should write");

        let original_config_home = std::env::var("CLAW_CONFIG_HOME").ok();
        std::env::set_var("CLAW_CONFIG_HOME", &config_home);
        let adapter = with_current_dir(&cwd, || {
            cli_api_adapter_for_model("local-agent", false, PermissionMode::WorkspaceWrite)
        })
        .expect("cli model should resolve to an adapter");
        match original_config_home {
            Some(value) => std::env::set_var("CLAW_CONFIG_HOME", value),
            None => std::env::remove_var("CLAW_CONFIG_HOME"),
        }

        match adapter {
            CliApiAdapter::Generic(client) => {
                assert_eq!(client.command, "fake-ai-cli");
                assert_eq!(client.args, vec!["run", "--model", "local-model", "-"]);
            }
            CliApiAdapter::Codex(_) => panic!("generic cli model should not use codex adapter"),
        }

        std::fs::remove_dir_all(root).expect("temp root should clean up");
    }

    #[test]
    fn config_value_resolver_supports_env_templates_and_escapes() {
        std::env::set_var("CLAWIE_TEST_TOKEN", "resolved");
        assert_eq!(
            resolve_config_value("Bearer $CLAWIE_TEST_TOKEN").as_deref(),
            Some("Bearer resolved")
        );
        assert_eq!(
            resolve_config_value("${CLAWIE_TEST_TOKEN}:$$:$!").as_deref(),
            Some("resolved:$:!")
        );
        std::env::remove_var("CLAWIE_TEST_TOKEN");
    }

    #[test]
    fn experimental_report_mentions_uninterrupted_mode() {
        let report = format_experimental_report(true, "danger-full-access");
        assert!(report.contains("Uninterrupted    enabled"));
        assert!(report.contains("danger-full-access"));
        assert!(report.contains("/experimental on"));
    }

    #[test]
    fn upsert_export_line_replaces_existing_key_without_dropping_others() {
        let contents = "export OPENAI_API_KEY='old'\nexport XAI_API_KEY='keep'\n";
        let updated = upsert_export_line(contents, "OPENAI_API_KEY", "new");
        assert!(updated.contains("export OPENAI_API_KEY='new'"));
        assert!(updated.contains("export XAI_API_KEY='keep'"));
        assert!(!updated.contains("export OPENAI_API_KEY='old'"));
    }

    #[test]
    fn persist_provider_api_key_writes_launcher_provider_env() {
        let _guard = env_lock();
        let root = temp_dir();
        let config_home = root.join("config-home");
        std::env::set_var("CLAW_CONFIG_HOME", &config_home);

        let path = persist_provider_api_key("OPENAI_API_KEY", "sk-test")
            .expect("provider env should persist");
        let contents = std::fs::read_to_string(&path).expect("provider env should be readable");

        assert_eq!(path, config_home.join("launcher-provider.env"));
        assert!(contents.contains("export OPENAI_API_KEY='sk-test'"));

        std::env::remove_var("CLAW_CONFIG_HOME");
    }

    #[test]
    fn status_line_reports_model_and_token_totals() {
        let status = format_status_report(
            "claude-sonnet",
            StatusUsage {
                message_count: 7,
                turns: 3,
                latest: runtime::TokenUsage {
                    input_tokens: 5,
                    output_tokens: 4,
                    cache_creation_input_tokens: 1,
                    cache_read_input_tokens: 0,
                },
                cumulative: runtime::TokenUsage {
                    input_tokens: 20,
                    output_tokens: 8,
                    cache_creation_input_tokens: 2,
                    cache_read_input_tokens: 1,
                },
                estimated_tokens: 128,
            },
            "workspace-write",
            &super::StatusContext {
                cwd: PathBuf::from("/tmp/project"),
                session_path: Some(PathBuf::from("session.jsonl")),
                loaded_config_files: 2,
                discovered_config_files: 3,
                memory_file_count: 4,
                project_root: Some(PathBuf::from("/tmp")),
                git_branch: Some("main".to_string()),
                git_summary: GitWorkspaceSummary {
                    changed_files: 3,
                    staged_files: 1,
                    unstaged_files: 1,
                    untracked_files: 1,
                    conflicted_files: 0,
                },
                sandbox_status: runtime::SandboxStatus::default(),
            },
        );
        assert!(status.contains("Status"));
        assert!(status.contains("Model            claude-sonnet"));
        assert!(status.contains("Permission mode  workspace-write"));
        assert!(status.contains("Messages         7"));
        assert!(status.contains("Latest total     10"));
        assert!(status.contains("Cumulative total 31"));
        assert!(status.contains("Cwd              /tmp/project"));
        assert!(status.contains("Project root     /tmp"));
        assert!(status.contains("Git branch       main"));
        assert!(
            status.contains("Git state        dirty · 3 files · 1 staged, 1 unstaged, 1 untracked")
        );
        assert!(status.contains("Changed files    3"));
        assert!(status.contains("Staged           1"));
        assert!(status.contains("Unstaged         1"));
        assert!(status.contains("Untracked        1"));
        assert!(status.contains("Session          session.jsonl"));
        assert!(status.contains("Config files     loaded 2/3"));
        assert!(status.contains("Memory files     4"));
        assert!(status.contains("Suggested flow   /status → /diff → /commit"));
    }

    #[test]
    fn commit_reports_surface_workspace_context() {
        let summary = GitWorkspaceSummary {
            changed_files: 2,
            staged_files: 1,
            unstaged_files: 1,
            untracked_files: 0,
            conflicted_files: 0,
        };

        let preflight = format_commit_preflight_report(Some("feature/ux"), summary);
        assert!(preflight.contains("Result           ready"));
        assert!(preflight.contains("Branch           feature/ux"));
        assert!(preflight.contains("Workspace        dirty · 2 files · 1 staged, 1 unstaged"));
        assert!(preflight
            .contains("Action           create a git commit from the current workspace changes"));
    }

    #[test]
    fn commit_skipped_report_points_to_next_steps() {
        let report = format_commit_skipped_report();
        assert!(report.contains("Reason           no workspace changes"));
        assert!(report
            .contains("Action           create a git commit from the current workspace changes"));
        assert!(report.contains("/status to inspect context"));
        assert!(report.contains("/diff to inspect repo changes"));
    }

    #[test]
    fn runtime_slash_reports_describe_command_behavior() {
        let bughunter = format_bughunter_report(Some("runtime"));
        assert!(bughunter.contains("Scope            runtime"));
        assert!(bughunter.contains("inspect the selected code for likely bugs"));

        let ultraplan = format_ultraplan_report(Some("ship the release"));
        assert!(ultraplan.contains("Task             ship the release"));
        assert!(ultraplan.contains("break work into a multi-step execution plan"));

        let pr = format_pr_report("feature/ux", Some("ready for review"));
        assert!(pr.contains("Branch           feature/ux"));
        assert!(pr.contains("draft or create a pull request"));

        let issue = format_issue_report(Some("flaky test"));
        assert!(issue.contains("Context          flaky test"));
        assert!(issue.contains("draft or create a GitHub issue"));
    }

    #[test]
    fn no_arg_commands_reject_unexpected_arguments() {
        assert!(validate_no_args("/commit", None).is_ok());

        let error = validate_no_args("/commit", Some("now"))
            .expect_err("unexpected arguments should fail")
            .to_string();
        assert!(error.contains("/commit does not accept arguments"));
        assert!(error.contains("Received: now"));
    }

    #[test]
    fn config_report_supports_section_views() {
        let report = render_config_report(Some("env")).expect("config report should render");
        assert!(report.contains("Merged section: env"));
        let plugins_report =
            render_config_report(Some("plugins")).expect("plugins config report should render");
        assert!(plugins_report.contains("Merged section: plugins"));
    }

    #[test]
    fn memory_report_uses_sectioned_layout() {
        let report = render_memory_report().expect("memory report should render");
        assert!(report.contains("Memory"));
        assert!(report.contains("Working directory"));
        assert!(report.contains("Instruction files"));
        assert!(report.contains("Discovered files"));
    }

    #[test]
    fn config_report_uses_sectioned_layout() {
        let report = render_config_report(None).expect("config report should render");
        assert!(report.contains("Config"));
        assert!(report.contains("Discovered files"));
        assert!(report.contains("Merged JSON"));
    }

    #[test]
    fn parses_git_status_metadata() {
        let _guard = env_lock();
        let temp_root = temp_dir();
        fs::create_dir_all(&temp_root).expect("root dir");
        let (project_root, branch) = parse_git_status_metadata_for(
            &temp_root,
            Some(
                "## rcc/cli...origin/rcc/cli
 M src/main.rs",
            ),
        );
        assert_eq!(branch.as_deref(), Some("rcc/cli"));
        assert!(project_root.is_none());
        fs::remove_dir_all(temp_root).expect("cleanup temp dir");
    }

    #[test]
    fn parses_detached_head_from_status_snapshot() {
        let _guard = env_lock();
        assert_eq!(
            parse_git_status_branch(Some(
                "## HEAD (no branch)
 M src/main.rs"
            )),
            Some("detached HEAD".to_string())
        );
    }

    #[test]
    fn parses_git_workspace_summary_counts() {
        let summary = parse_git_workspace_summary(Some(
            "## feature/ux
M  src/main.rs
 M README.md
?? notes.md
UU conflicted.rs",
        ));

        assert_eq!(
            summary,
            GitWorkspaceSummary {
                changed_files: 4,
                staged_files: 2,
                unstaged_files: 2,
                untracked_files: 1,
                conflicted_files: 1,
            }
        );
        assert_eq!(
            summary.headline(),
            "dirty · 4 files · 2 staged, 2 unstaged, 1 untracked, 1 conflicted"
        );
    }

    #[test]
    fn render_diff_report_shows_clean_tree_for_committed_repo() {
        let _guard = env_lock();
        let root = temp_dir();
        fs::create_dir_all(&root).expect("root dir");
        git(&["init", "--quiet"], &root);
        git(&["config", "user.email", "tests@example.com"], &root);
        git(&["config", "user.name", "Rusty Claude Tests"], &root);
        fs::write(root.join("tracked.txt"), "hello\n").expect("write file");
        git(&["add", "tracked.txt"], &root);
        git(&["commit", "-m", "init", "--quiet"], &root);

        let report = render_diff_report_for(&root).expect("diff report should render");
        assert!(report.contains("clean working tree"));

        fs::remove_dir_all(root).expect("cleanup temp dir");
    }

    #[test]
    fn render_diff_report_includes_staged_and_unstaged_sections() {
        let _guard = env_lock();
        let root = temp_dir();
        fs::create_dir_all(&root).expect("root dir");
        git(&["init", "--quiet"], &root);
        git(&["config", "user.email", "tests@example.com"], &root);
        git(&["config", "user.name", "Rusty Claude Tests"], &root);
        fs::write(root.join("tracked.txt"), "hello\n").expect("write file");
        git(&["add", "tracked.txt"], &root);
        git(&["commit", "-m", "init", "--quiet"], &root);

        fs::write(root.join("tracked.txt"), "hello\nstaged\n").expect("update file");
        git(&["add", "tracked.txt"], &root);
        fs::write(root.join("tracked.txt"), "hello\nstaged\nunstaged\n")
            .expect("update file twice");

        let report = render_diff_report_for(&root).expect("diff report should render");
        assert!(report.contains("Staged changes:"));
        assert!(report.contains("Unstaged changes:"));
        assert!(report.contains("tracked.txt"));

        fs::remove_dir_all(root).expect("cleanup temp dir");
    }

    #[test]
    fn render_diff_report_omits_ignored_files() {
        let _guard = env_lock();
        let root = temp_dir();
        fs::create_dir_all(&root).expect("root dir");
        git(&["init", "--quiet"], &root);
        git(&["config", "user.email", "tests@example.com"], &root);
        git(&["config", "user.name", "Rusty Claude Tests"], &root);
        fs::write(root.join(".gitignore"), ".omx/\nignored.txt\n").expect("write gitignore");
        fs::write(root.join("tracked.txt"), "hello\n").expect("write tracked");
        git(&["add", ".gitignore", "tracked.txt"], &root);
        git(&["commit", "-m", "init", "--quiet"], &root);
        fs::create_dir_all(root.join(".omx")).expect("write omx dir");
        fs::write(root.join(".omx").join("state.json"), "{}").expect("write ignored omx");
        fs::write(root.join("ignored.txt"), "secret\n").expect("write ignored file");
        fs::write(root.join("tracked.txt"), "hello\nworld\n").expect("write tracked change");

        let report = render_diff_report_for(&root).expect("diff report should render");
        assert!(report.contains("tracked.txt"));
        assert!(!report.contains("+++ b/ignored.txt"));
        assert!(!report.contains("+++ b/.omx/state.json"));

        fs::remove_dir_all(root).expect("cleanup temp dir");
    }

    #[test]
    fn resume_diff_command_renders_report_for_saved_session() {
        let _guard = env_lock();
        let root = temp_dir();
        fs::create_dir_all(&root).expect("root dir");
        git(&["init", "--quiet"], &root);
        git(&["config", "user.email", "tests@example.com"], &root);
        git(&["config", "user.name", "Rusty Claude Tests"], &root);
        fs::write(root.join("tracked.txt"), "hello\n").expect("write tracked");
        git(&["add", "tracked.txt"], &root);
        git(&["commit", "-m", "init", "--quiet"], &root);
        fs::write(root.join("tracked.txt"), "hello\nworld\n").expect("modify tracked");
        let session_path = root.join("session.json");
        Session::new()
            .save_to_path(&session_path)
            .expect("session should save");

        let session = Session::load_from_path(&session_path).expect("session should load");
        let outcome = with_current_dir(&root, || {
            run_resume_command(&session_path, &session, &SlashCommand::Diff)
                .expect("resume diff should work")
        });
        let message = outcome.message.expect("diff message should exist");
        assert!(message.contains("Unstaged changes:"));
        assert!(message.contains("tracked.txt"));

        fs::remove_dir_all(root).expect("cleanup temp dir");
    }

    #[test]
    fn test_artifact_resume_commands() {
        let root = temp_dir();
        fs::create_dir_all(&root).expect("create root");
        let session_path = root.join("session.json");
        let session = Session::new();
        session
            .save_to_path(&session_path)
            .expect("session should save");

        let old_config_home = std::env::var("CLAW_CONFIG_HOME");
        std::env::set_var("CLAW_CONFIG_HOME", &root);

        // 1. Initially artifacts should be empty
        let outcome = run_resume_command(&session_path, &session, &SlashCommand::Artifacts)
            .expect("resume artifacts should work");
        let message = outcome.message.expect("message should exist");
        assert!(message.contains("no artifacts in this session"));

        // 2. Create an artifact
        let outcome = run_resume_command(
            &session_path,
            &session,
            &SlashCommand::ArtifactCreate {
                name: Some("test_art.md".to_string()),
            },
        )
        .expect("resume artifact-create should work");
        let message = outcome.message.expect("message should exist");
        assert!(message.contains("created artifact: test_art.md"));

        // 3. View the artifact
        let outcome = run_resume_command(
            &session_path,
            &session,
            &SlashCommand::ArtifactView {
                name: Some("test_art.md".to_string()),
            },
        )
        .expect("resume artifact-view should work");
        let message = outcome.message.expect("message should exist");
        assert!(message.contains("name: test_art.md"));
        assert!(message.contains("Manual artifact creation."));

        // 4. List artifacts again
        let outcome = run_resume_command(&session_path, &session, &SlashCommand::Artifacts)
            .expect("resume artifacts should work");
        let message = outcome.message.expect("message should exist");
        assert!(message.contains("total: 1"));
        assert!(message.contains("test_art.md"));

        if let Ok(val) = old_config_home {
            std::env::set_var("CLAW_CONFIG_HOME", val);
        } else {
            std::env::remove_var("CLAW_CONFIG_HOME");
        }
        fs::remove_dir_all(root).expect("cleanup temp dir");
    }

    #[test]
    fn status_context_reads_real_workspace_metadata() {
        let context = status_context(None).expect("status context should load");
        assert!(context.cwd.is_absolute());
        assert!(context.discovered_config_files >= context.loaded_config_files);
        assert!(context.loaded_config_files <= context.discovered_config_files);
    }

    #[test]
    fn normalizes_supported_permission_modes() {
        assert_eq!(normalize_permission_mode("read-only"), Some("read-only"));
        assert_eq!(
            normalize_permission_mode("workspace-write"),
            Some("workspace-write")
        );
        assert_eq!(
            normalize_permission_mode("danger-full-access"),
            Some("danger-full-access")
        );
        assert_eq!(normalize_permission_mode("unknown"), None);
    }

    #[test]
    fn clear_command_requires_explicit_confirmation_flag() {
        assert_eq!(
            SlashCommand::parse("/clear"),
            Ok(Some(SlashCommand::Clear { confirm: false }))
        );
        assert_eq!(
            SlashCommand::parse("/clear --confirm"),
            Ok(Some(SlashCommand::Clear { confirm: true }))
        );
    }

    #[test]
    fn parses_resume_and_config_slash_commands() {
        assert_eq!(
            SlashCommand::parse("/resume saved-session.jsonl"),
            Ok(Some(SlashCommand::Resume {
                session_path: Some("saved-session.jsonl".to_string())
            }))
        );
        assert_eq!(
            SlashCommand::parse("/clear --confirm"),
            Ok(Some(SlashCommand::Clear { confirm: true }))
        );
        assert_eq!(
            SlashCommand::parse("/config"),
            Ok(Some(SlashCommand::Config { section: None }))
        );
        assert_eq!(
            SlashCommand::parse("/config env"),
            Ok(Some(SlashCommand::Config {
                section: Some("env".to_string())
            }))
        );
        assert_eq!(
            SlashCommand::parse("/memory"),
            Ok(Some(SlashCommand::Memory))
        );
        assert_eq!(SlashCommand::parse("/init"), Ok(Some(SlashCommand::Init)));
        assert_eq!(
            SlashCommand::parse("/session fork incident-review"),
            Ok(Some(SlashCommand::Session {
                action: Some("fork".to_string()),
                target: Some("incident-review".to_string())
            }))
        );
    }

    #[test]
    fn help_mentions_jsonl_resume_examples() {
        let mut help = Vec::new();
        print_help_to(&mut help).expect("help should render");
        let help = String::from_utf8(help).expect("help should be utf8");
        assert!(help.contains("claw --resume [SESSION.jsonl|session-id|latest]"));
        assert!(help.contains("Use `latest` with --resume, /resume, or /session switch"));
        assert!(help.contains("claw --resume latest"));
        assert!(help.contains("claw --resume latest /status /diff /export notes.txt"));
    }

    #[test]
    fn managed_sessions_default_to_jsonl_and_resolve_legacy_json() {
        let _env_guard = env_lock();
        let _guard = cwd_lock().lock().expect("cwd lock");
        let workspace = temp_workspace("session-resolution");
        std::fs::create_dir_all(&workspace).expect("workspace should create");
        let claw_home = workspace.join("home").join(".claw");
        std::fs::create_dir_all(&claw_home).expect("claw home should create");
        let previous = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(&workspace).expect("switch cwd");
        std::env::set_var("CLAW_CONFIG_HOME", &claw_home);

        let handle = create_managed_session_handle("session-alpha").expect("jsonl handle");
        assert!(handle.path.ends_with("session-alpha.jsonl"));

        let legacy_path = claw_home.join("sessions").join("legacy.json");
        std::fs::create_dir_all(
            legacy_path
                .parent()
                .expect("legacy path should have parent directory"),
        )
        .expect("session dir should exist");
        Session::new()
            .with_persistence_path(legacy_path.clone())
            .save_to_path(&legacy_path)
            .expect("legacy session should save");

        let resolved = resolve_session_reference("legacy").expect("legacy session should resolve");
        assert_eq!(
            resolved
                .path
                .canonicalize()
                .expect("resolved path should exist"),
            legacy_path
                .canonicalize()
                .expect("legacy path should exist")
        );

        std::env::remove_var("CLAW_CONFIG_HOME");
        std::env::set_current_dir(previous).expect("restore cwd");
        std::fs::remove_dir_all(workspace).expect("workspace should clean up");
    }

    #[test]
    fn latest_session_alias_resolves_most_recent_managed_session() {
        let _env_guard = env_lock();
        let _guard = cwd_lock().lock().expect("cwd lock");
        let workspace = temp_workspace("latest-session-alias");
        std::fs::create_dir_all(&workspace).expect("workspace should create");
        let previous = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(&workspace).expect("switch cwd");

        let older = create_managed_session_handle("session-older").expect("older handle");
        Session::new()
            .with_persistence_path(older.path.clone())
            .save_to_path(&older.path)
            .expect("older session should save");
        std::thread::sleep(Duration::from_millis(20));
        let newer = create_managed_session_handle("session-newer").expect("newer handle");
        Session::new()
            .with_persistence_path(newer.path.clone())
            .save_to_path(&newer.path)
            .expect("newer session should save");

        let resolved = resolve_session_reference("latest").expect("latest session should resolve");
        assert_eq!(
            resolved
                .path
                .canonicalize()
                .expect("resolved path should exist"),
            newer.path.canonicalize().expect("newer path should exist")
        );

        std::env::set_current_dir(previous).expect("restore cwd");
        std::fs::remove_dir_all(workspace).expect("workspace should clean up");
    }

    #[test]
    fn unknown_slash_command_guidance_suggests_nearby_commands() {
        let message = format_unknown_slash_command("stats");
        assert!(message.contains("Unknown slash command: /stats"));
        assert!(message.contains("/status"));
        assert!(message.contains("/help"));
    }

    #[test]
    fn resume_usage_mentions_latest_shortcut() {
        let usage = render_resume_usage();
        assert!(usage.contains("/resume <session-path|session-id|latest>"));
        assert!(usage.contains("~/.claw/sessions/<session-id>.jsonl"));
        assert!(usage.contains("/session list"));
    }

    #[test]
    fn greeting_fallback_returns_visible_reply_for_empty_turn() {
        let summary = runtime::TurnSummary {
            assistant_messages: vec![ConversationMessage::assistant(vec![])],
            tool_results: vec![],
            usage: TokenUsage::default(),
            iterations: 0,
            auto_compaction: None,
            prompt_cache_events: Vec::new(),
        };

        assert_eq!(
            final_assistant_text_or_fallback("hello", &summary),
            "Hello. What do you want to work on?"
        );
    }

    fn cwd_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn temp_workspace(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time should be after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("claw-cli-{label}-{nanos}"))
    }

    #[test]
    fn init_template_mentions_detected_rust_workspace() {
        let _guard = cwd_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let rendered = crate::init::render_init_claude_md(&workspace_root);
        assert!(rendered.contains("# CLAUDE.md"));
        assert!(rendered.contains("cargo clippy --workspace --all-targets -- -D warnings"));
    }

    #[test]
    fn converts_tool_roundtrip_messages() {
        let messages = vec![
            ConversationMessage::user_text("hello"),
            ConversationMessage::assistant(vec![ContentBlock::ToolUse {
                id: "tool-1".to_string(),
                name: "bash".to_string(),
                input: "{\"command\":\"pwd\"}".to_string(),
            }]),
            ConversationMessage {
                role: MessageRole::Tool,
                blocks: vec![ContentBlock::ToolResult {
                    tool_use_id: "tool-1".to_string(),
                    tool_name: "bash".to_string(),
                    output: "ok".to_string(),
                    is_error: false,
                }],
                usage: None,
            },
        ];

        let converted = super::convert_messages(&messages);
        assert_eq!(converted.len(), 3);
        assert_eq!(converted[1].role, "assistant");
        assert_eq!(converted[2].role, "user");
    }
    #[test]
    fn repl_help_mentions_history_completion_and_multiline() {
        let help = render_repl_help();
        assert!(help.contains("Up/Down"));
        assert!(help.contains("Tab"));
        assert!(help.contains("Shift+Enter/Ctrl+J"));
    }

    #[test]
    fn tool_rendering_helpers_compact_output() {
        let start = format_tool_call_start("read_file", r#"{"path":"src/main.rs"}"#);
        assert!(start.contains("read"));
        assert!(start.contains("src/main.rs"));

        let done = format_tool_result(
            "read_file",
            r#"{"file":{"filePath":"src/main.rs","content":"hello","numLines":1,"startLine":1,"totalLines":1}}"#,
            false,
        );
        assert!(done.contains("📄 Read src/main.rs"));
        assert!(done.contains("hello"));
    }

    #[test]
    fn tool_rendering_truncates_large_read_output_for_display_only() {
        let content = (0..200)
            .map(|index| format!("line {index:03}"))
            .collect::<Vec<_>>()
            .join("\n");
        let output = json!({
            "file": {
                "filePath": "src/main.rs",
                "content": content,
                "numLines": 200,
                "startLine": 1,
                "totalLines": 200
            }
        })
        .to_string();

        let rendered = format_tool_result("read_file", &output, false);

        assert!(rendered.contains("line 000"));
        assert!(rendered.contains("line 079"));
        assert!(!rendered.contains("line 199"));
        assert!(rendered.contains("full result preserved in session"));
        assert!(output.contains("line 199"));
    }

    #[test]
    fn tool_rendering_truncates_large_bash_output_for_display_only() {
        let stdout = (0..120)
            .map(|index| format!("stdout {index:03}"))
            .collect::<Vec<_>>()
            .join("\n");
        let output = json!({
            "stdout": stdout,
            "stderr": "",
            "returnCodeInterpretation": "completed successfully"
        })
        .to_string();

        let rendered = format_tool_result("bash", &output, false);

        assert!(rendered.contains("stdout 000"));
        assert!(rendered.contains("stdout 059"));
        assert!(!rendered.contains("stdout 119"));
        assert!(rendered.contains("full result preserved in session"));
        assert!(output.contains("stdout 119"));
    }

    #[test]
    fn tool_rendering_truncates_generic_long_output_for_display_only() {
        let items = (0..120)
            .map(|index| format!("payload {index:03}"))
            .collect::<Vec<_>>();
        let output = json!({
            "summary": "plugin payload",
            "items": items,
        })
        .to_string();

        let rendered = format_tool_result("plugin_echo", &output, false);

        assert!(rendered.contains("plugin_echo"));
        assert!(rendered.contains("payload 000"));
        assert!(rendered.contains("payload 040"));
        assert!(!rendered.contains("payload 080"));
        assert!(!rendered.contains("payload 119"));
        assert!(rendered.contains("full result preserved in session"));
        assert!(output.contains("payload 119"));
    }

    #[test]
    fn tool_rendering_truncates_raw_generic_output_for_display_only() {
        let output = (0..120)
            .map(|index| format!("raw {index:03}"))
            .collect::<Vec<_>>()
            .join("\n");

        let rendered = format_tool_result("plugin_echo", &output, false);

        assert!(rendered.contains("plugin_echo"));
        assert!(rendered.contains("raw 000"));
        assert!(rendered.contains("raw 059"));
        assert!(!rendered.contains("raw 119"));
        assert!(rendered.contains("full result preserved in session"));
        assert!(output.contains("raw 119"));
    }

    #[test]
    fn ultraplan_progress_lines_include_phase_step_and_elapsed_status() {
        let snapshot = InternalPromptProgressState {
            command_label: "Ultraplan",
            task_label: "ship plugin progress".to_string(),
            step: 3,
            phase: "running read_file".to_string(),
            detail: Some("reading rust/crates/rusty-claude-cli/src/main.rs".to_string()),
            saw_final_text: false,
        };

        let started = format_internal_prompt_progress_line(
            InternalPromptProgressEvent::Started,
            &snapshot,
            Duration::from_secs(0),
            None,
        );
        let heartbeat = format_internal_prompt_progress_line(
            InternalPromptProgressEvent::Heartbeat,
            &snapshot,
            Duration::from_secs(9),
            None,
        );
        let completed = format_internal_prompt_progress_line(
            InternalPromptProgressEvent::Complete,
            &snapshot,
            Duration::from_secs(12),
            None,
        );
        let failed = format_internal_prompt_progress_line(
            InternalPromptProgressEvent::Failed,
            &snapshot,
            Duration::from_secs(12),
            Some("network timeout"),
        );

        assert!(started.contains("planning started"));
        assert!(started.contains("current step 3"));
        assert!(heartbeat.contains("heartbeat"));
        assert!(heartbeat.contains("9s elapsed"));
        assert!(heartbeat.contains("phase running read_file"));
        assert!(completed.contains("completed"));
        assert!(completed.contains("3 steps total"));
        assert!(failed.contains("failed"));
        assert!(failed.contains("network timeout"));
    }

    #[test]
    fn describe_tool_progress_summarizes_known_tools() {
        assert_eq!(
            describe_tool_progress("read_file", r#"{"path":"src/main.rs"}"#),
            "reading src/main.rs"
        );
        assert!(
            describe_tool_progress("bash", r#"{"command":"cargo test -p rusty-claude-cli"}"#)
                .contains("cargo test -p rusty-claude-cli")
        );
        assert_eq!(
            describe_tool_progress("grep_search", r#"{"pattern":"ultraplan","path":"rust"}"#),
            "grep `ultraplan` in rust"
        );
    }

    #[test]
    fn push_output_block_renders_markdown_text() {
        let mut out = Vec::new();
        let mut events = Vec::new();
        let mut pending_tool = None;

        push_output_block(
            OutputContentBlock::Text {
                text: "# Heading".to_string(),
            },
            &mut out,
            &mut events,
            &mut pending_tool,
            false,
        )
        .expect("text block should render");

        let rendered = String::from_utf8(out).expect("utf8");
        assert!(rendered.contains("Heading"));
        assert!(rendered.contains('\u{1b}'));
    }

    #[test]
    fn push_output_block_skips_empty_object_prefix_for_tool_streams() {
        let mut out = Vec::new();
        let mut events = Vec::new();
        let mut pending_tool = None;

        push_output_block(
            OutputContentBlock::ToolUse {
                id: "tool-1".to_string(),
                name: "read_file".to_string(),
                input: json!({}),
            },
            &mut out,
            &mut events,
            &mut pending_tool,
            true,
        )
        .expect("tool block should accumulate");

        assert!(events.is_empty());
        assert_eq!(
            pending_tool,
            Some(("tool-1".to_string(), "read_file".to_string(), String::new(),))
        );
    }

    #[test]
    fn response_to_events_preserves_empty_object_json_input_outside_streaming() {
        let mut out = Vec::new();
        let events = response_to_events(
            MessageResponse {
                id: "msg-1".to_string(),
                kind: "message".to_string(),
                model: "claude-opus-4-6".to_string(),
                role: "assistant".to_string(),
                content: vec![OutputContentBlock::ToolUse {
                    id: "tool-1".to_string(),
                    name: "read_file".to_string(),
                    input: json!({}),
                }],
                stop_reason: Some("tool_use".to_string()),
                stop_sequence: None,
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                },
                request_id: None,
            },
            &mut out,
        )
        .expect("response conversion should succeed");

        assert!(matches!(
            &events[0],
            AssistantEvent::ToolUse { name, input, .. }
                if name == "read_file" && input == "{}"
        ));
    }

    #[test]
    fn response_to_events_preserves_non_empty_json_input_outside_streaming() {
        let mut out = Vec::new();
        let events = response_to_events(
            MessageResponse {
                id: "msg-2".to_string(),
                kind: "message".to_string(),
                model: "claude-opus-4-6".to_string(),
                role: "assistant".to_string(),
                content: vec![OutputContentBlock::ToolUse {
                    id: "tool-2".to_string(),
                    name: "read_file".to_string(),
                    input: json!({ "path": "rust/Cargo.toml" }),
                }],
                stop_reason: Some("tool_use".to_string()),
                stop_sequence: None,
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                },
                request_id: None,
            },
            &mut out,
        )
        .expect("response conversion should succeed");

        assert!(matches!(
            &events[0],
            AssistantEvent::ToolUse { name, input, .. }
                if name == "read_file" && input == "{\"path\":\"rust/Cargo.toml\"}"
        ));
    }

    #[test]
    fn response_to_events_ignores_thinking_blocks() {
        let mut out = Vec::new();
        let events = response_to_events(
            MessageResponse {
                id: "msg-3".to_string(),
                kind: "message".to_string(),
                model: "claude-opus-4-6".to_string(),
                role: "assistant".to_string(),
                content: vec![
                    OutputContentBlock::Thinking {
                        thinking: "step 1".to_string(),
                        signature: Some("sig_123".to_string()),
                    },
                    OutputContentBlock::Text {
                        text: "Final answer".to_string(),
                    },
                ],
                stop_reason: Some("end_turn".to_string()),
                stop_sequence: None,
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                },
                request_id: None,
            },
            &mut out,
        )
        .expect("response conversion should succeed");

        assert!(matches!(
            &events[0],
            AssistantEvent::TextDelta(text) if text == "Final answer"
        ));
        assert!(!String::from_utf8(out).expect("utf8").contains("step 1"));
    }

    #[test]
    fn build_runtime_plugin_state_merges_plugin_hooks_into_runtime_features() {
        let config_home = temp_dir();
        let workspace = temp_dir();
        let source_root = temp_dir();
        fs::create_dir_all(&config_home).expect("config home");
        fs::create_dir_all(&workspace).expect("workspace");
        fs::create_dir_all(&source_root).expect("source root");
        write_plugin_fixture(&source_root, "hook-runtime-demo", true, false);

        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        manager
            .install(source_root.to_str().expect("utf8 source path"))
            .expect("plugin install should succeed");
        let loader = ConfigLoader::new(&workspace, &config_home);
        let runtime_config = loader.load().expect("runtime config should load");
        let state = build_runtime_plugin_state_with_loader(&workspace, &loader, &runtime_config)
            .expect("plugin state should load");
        let pre_hooks = state.feature_config.hooks().pre_tool_use();
        assert_eq!(pre_hooks.len(), 1);
        assert!(
            pre_hooks[0].ends_with("hooks/pre.sh"),
            "expected installed plugin hook path, got {pre_hooks:?}"
        );

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(workspace);
        let _ = fs::remove_dir_all(source_root);
    }

    #[test]
    fn build_runtime_plugin_state_discovers_mcp_tools_and_surfaces_pending_servers() {
        let config_home = temp_dir();
        let workspace = temp_dir();
        fs::create_dir_all(&config_home).expect("config home");
        fs::create_dir_all(&workspace).expect("workspace");
        let script_path = workspace.join("fixture-mcp.py");
        write_mcp_server_fixture(&script_path);
        fs::write(
            config_home.join("settings.json"),
            format!(
                r#"{{
                  "mcpServers": {{
                    "alpha": {{
                      "command": "python3",
                      "args": ["{}"]
                    }},
                    "broken": {{
                      "command": "python3",
                      "args": ["-c", "import sys; sys.exit(0)"]
                    }}
                  }}
                }}"#,
                script_path.to_string_lossy()
            ),
        )
        .expect("write mcp settings");

        let loader = ConfigLoader::new(&workspace, &config_home);
        let runtime_config = loader.load().expect("runtime config should load");
        let state = build_runtime_plugin_state_with_loader(&workspace, &loader, &runtime_config)
            .expect("runtime plugin state should load");

        let allowed = state
            .tool_registry
            .normalize_allowed_tools(&["mcp__alpha__echo".to_string(), "MCPTool".to_string()])
            .expect("mcp tools should be allow-listable")
            .expect("allow-list should exist");
        assert!(allowed.contains("mcp__alpha__echo"));
        assert!(allowed.contains("MCPTool"));

        let mut executor = CliToolExecutor::new(
            None,
            false,
            state.tool_registry.clone(),
            state.mcp_state.clone(),
        );

        let tool_output = executor
            .execute("mcp__alpha__echo", r#"{"text":"hello"}"#)
            .expect("discovered mcp tool should execute");
        let tool_json: serde_json::Value =
            serde_json::from_str(&tool_output).expect("tool output should be json");
        assert_eq!(tool_json["structuredContent"]["echoed"], "hello");

        let wrapped_output = executor
            .execute(
                "MCPTool",
                r#"{"qualifiedName":"mcp__alpha__echo","arguments":{"text":"wrapped"}}"#,
            )
            .expect("generic mcp wrapper should execute");
        let wrapped_json: serde_json::Value =
            serde_json::from_str(&wrapped_output).expect("wrapped output should be json");
        assert_eq!(wrapped_json["structuredContent"]["echoed"], "wrapped");

        let search_output = executor
            .execute("ToolSearch", r#"{"query":"alpha echo","max_results":5}"#)
            .expect("tool search should execute");
        let search_json: serde_json::Value =
            serde_json::from_str(&search_output).expect("search output should be json");
        assert_eq!(search_json["matches"][0], "mcp__alpha__echo");
        assert_eq!(search_json["pending_mcp_servers"][0], "broken");
        assert_eq!(
            search_json["mcp_degraded"]["failed_servers"][0]["server_name"],
            "broken"
        );
        assert_eq!(
            search_json["mcp_degraded"]["failed_servers"][0]["phase"],
            "tool_discovery"
        );
        assert_eq!(
            search_json["mcp_degraded"]["available_tools"][0],
            "mcp__alpha__echo"
        );

        let listed = executor
            .execute("ListMcpResourcesTool", r#"{"server":"alpha"}"#)
            .expect("resources should list");
        let listed_json: serde_json::Value =
            serde_json::from_str(&listed).expect("resource output should be json");
        assert_eq!(listed_json["resources"][0]["uri"], "file://guide.txt");

        let read = executor
            .execute(
                "ReadMcpResourceTool",
                r#"{"server":"alpha","uri":"file://guide.txt"}"#,
            )
            .expect("resource should read");
        let read_json: serde_json::Value =
            serde_json::from_str(&read).expect("resource read output should be json");
        assert_eq!(
            read_json["contents"][0]["text"],
            "contents for file://guide.txt"
        );

        if let Some(mcp_state) = state.mcp_state {
            mcp_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .shutdown()
                .expect("mcp shutdown should succeed");
        }

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(workspace);
    }

    #[test]
    fn build_runtime_plugin_state_surfaces_unsupported_mcp_servers_structurally() {
        let config_home = temp_dir();
        let workspace = temp_dir();
        fs::create_dir_all(&config_home).expect("config home");
        fs::create_dir_all(&workspace).expect("workspace");
        fs::write(
            config_home.join("settings.json"),
            r#"{
              "mcpServers": {
                "remote": {
                  "url": "https://example.test/mcp"
                }
              }
            }"#,
        )
        .expect("write mcp settings");

        let loader = ConfigLoader::new(&workspace, &config_home);
        let runtime_config = loader.load().expect("runtime config should load");
        let state = build_runtime_plugin_state_with_loader(&workspace, &loader, &runtime_config)
            .expect("runtime plugin state should load");
        let mut executor = CliToolExecutor::new(
            None,
            false,
            state.tool_registry.clone(),
            state.mcp_state.clone(),
        );

        let search_output = executor
            .execute("ToolSearch", r#"{"query":"remote","max_results":5}"#)
            .expect("tool search should execute");
        let search_json: serde_json::Value =
            serde_json::from_str(&search_output).expect("search output should be json");
        assert_eq!(search_json["pending_mcp_servers"][0], "remote");
        assert_eq!(
            search_json["mcp_degraded"]["failed_servers"][0]["server_name"],
            "remote"
        );
        assert_eq!(
            search_json["mcp_degraded"]["failed_servers"][0]["phase"],
            "server_registration"
        );
        assert_eq!(
            search_json["mcp_degraded"]["failed_servers"][0]["error"]["context"]["transport"],
            "http"
        );

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(workspace);
    }

    #[test]
    fn build_runtime_runs_plugin_lifecycle_init_and_shutdown() {
        let config_home = temp_dir();
        // Inject a dummy API key so runtime construction succeeds without real credentials.
        // This test only exercises plugin lifecycle (init/shutdown), never calls the API.
        std::env::set_var("ANTHROPIC_API_KEY", "test-dummy-key-for-plugin-lifecycle");
        std::env::set_var("OPENAI_API_KEY", "test-dummy-key-for-plugin-lifecycle");
        let workspace = temp_dir();
        let source_root = temp_dir();
        fs::create_dir_all(&config_home).expect("config home");
        fs::create_dir_all(&workspace).expect("workspace");
        fs::create_dir_all(&source_root).expect("source root");
        write_plugin_fixture(&source_root, "lifecycle-runtime-demo", false, true);

        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        let install = manager
            .install(source_root.to_str().expect("utf8 source path"))
            .expect("plugin install should succeed");
        let log_path = install.install_path.join("lifecycle.log");
        let loader = ConfigLoader::new(&workspace, &config_home);
        let runtime_config = loader.load().expect("runtime config should load");
        let runtime_plugin_state =
            build_runtime_plugin_state_with_loader(&workspace, &loader, &runtime_config)
                .expect("plugin state should load");
        let mut runtime = build_runtime_with_plugin_state(
            Session::new(),
            "runtime-plugin-lifecycle",
            DEFAULT_MODEL.to_string(),
            vec!["test system prompt".to_string()],
            true,
            false,
            None,
            PermissionMode::DangerFullAccess,
            None,
            runtime_plugin_state,
        )
        .expect("runtime should build");

        assert_eq!(
            fs::read_to_string(&log_path).expect("init log should exist"),
            "init\n"
        );

        runtime
            .shutdown_plugins()
            .expect("plugin shutdown should succeed");

        assert_eq!(
            fs::read_to_string(&log_path).expect("shutdown log should exist"),
            "init\nshutdown\n"
        );

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(workspace);
        let _ = fs::remove_dir_all(source_root);
        std::env::remove_var("ANTHROPIC_API_KEY");
        std::env::remove_var("OPENAI_API_KEY");
    }
}

fn write_mcp_server_fixture(script_path: &Path) {
    let script = [
            "#!/usr/bin/env python3",
            "import json, sys",
            "",
            "def read_message():",
            "    header = b''",
            r"    while not header.endswith(b'\r\n\r\n'):",
            "        chunk = sys.stdin.buffer.read(1)",
            "        if not chunk:",
            "            return None",
            "        header += chunk",
            "    length = 0",
            r"    for line in header.decode().split('\r\n'):",
            r"        if line.lower().startswith('content-length:'):",
            "            length = int(line.split(':', 1)[1].strip())",
            "    payload = sys.stdin.buffer.read(length)",
            "    return json.loads(payload.decode())",
            "",
            "def send_message(message):",
            "    payload = json.dumps(message).encode()",
            r"    sys.stdout.buffer.write(f'Content-Length: {len(payload)}\r\n\r\n'.encode() + payload)",
            "    sys.stdout.buffer.flush()",
            "",
            "while True:",
            "    request = read_message()",
            "    if request is None:",
            "        break",
            "    method = request['method']",
            "    if method == 'initialize':",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'result': {",
            "                'protocolVersion': request['params']['protocolVersion'],",
            "                'capabilities': {'tools': {}, 'resources': {}},",
            "                'serverInfo': {'name': 'fixture', 'version': '1.0.0'}",
            "            }",
            "        })",
            "    elif method == 'tools/list':",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'result': {",
            "                'tools': [",
            "                    {",
            "                        'name': 'echo',",
            "                        'description': 'Echo from MCP fixture',",
            "                        'inputSchema': {",
            "                            'type': 'object',",
            "                            'properties': {'text': {'type': 'string'}},",
            "                            'required': ['text'],",
            "                            'additionalProperties': False",
            "                        },",
            "                        'annotations': {'readOnlyHint': True}",
            "                    }",
            "                ]",
            "            }",
            "        })",
            "    elif method == 'tools/call':",
            "        args = request['params'].get('arguments') or {}",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'result': {",
            "                'content': [{'type': 'text', 'text': f\"echo:{args.get('text', '')}\"}],",
            "                'structuredContent': {'echoed': args.get('text', '')},",
            "                'isError': False",
            "            }",
            "        })",
            "    elif method == 'resources/list':",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'result': {",
            "                'resources': [{'uri': 'file://guide.txt', 'name': 'guide', 'mimeType': 'text/plain'}]",
            "            }",
            "        })",
            "    elif method == 'resources/read':",
            "        uri = request['params']['uri']",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'result': {",
            "                'contents': [{'uri': uri, 'mimeType': 'text/plain', 'text': f'contents for {uri}'}]",
            "            }",
            "        })",
            "    else:",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'error': {'code': -32601, 'message': method}",
            "        })",
            "",
        ]
        .join("\n");
    fs::write(script_path, script).expect("mcp fixture script should write");
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
struct RustArtifactMetadata {
    summary: String,
    #[serde(default = "default_true")]
    user_facing: bool,
    #[serde(default)]
    request_feedback: bool,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    tags: Vec<String>,
}

fn default_true() -> bool {
    true
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
struct RustArtifactIndexEntry {
    artifact_id: String,
    name: String,
    metadata: RustArtifactMetadata,
    path: String,
}

struct RustArtifactStore {
    session_dir: PathBuf,
    index_path: PathBuf,
    index: HashMap<String, RustArtifactIndexEntry>,
}

impl RustArtifactStore {
    fn new(session_id: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let base_dir = claw_home_dir().join("artifacts");
        let session_dir = base_dir.join(session_id);
        fs::create_dir_all(&session_dir)?;
        let index_path = session_dir.join("_index.json");
        let mut index = HashMap::new();
        if index_path.exists() {
            let content = fs::read_to_string(&index_path)?;
            if !content.trim().is_empty() {
                index = serde_json::from_str(&content)?;
            }
        }
        Ok(Self {
            session_dir,
            index_path,
            index,
        })
    }

    fn save(&self) -> Result<(), Box<dyn std::error::Error>> {
        let content = serde_json::to_string_pretty(&self.index)?;
        fs::write(&self.index_path, content)?;
        Ok(())
    }

    fn create(
        &mut self,
        name: &str,
        content: &str,
        summary: &str,
    ) -> Result<RustArtifactIndexEntry, Box<dyn std::error::Error>> {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let artifact_id = format!("artifact-{millis}");
        let artifact_path = self.session_dir.join(name);

        if let Some(parent) = artifact_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&artifact_path, content)?;

        let now_str = format!("{millis}");
        let metadata = RustArtifactMetadata {
            summary: summary.to_string(),
            user_facing: true,
            request_feedback: false,
            created_at: now_str.clone(),
            updated_at: now_str,
            tags: Vec::new(),
        };

        let entry = RustArtifactIndexEntry {
            artifact_id: artifact_id.clone(),
            name: name.to_string(),
            metadata,
            path: artifact_path.to_string_lossy().to_string(),
        };

        self.index.insert(artifact_id, entry.clone());
        self.save()?;
        Ok(entry)
    }

    fn list_artifacts(&self) -> Vec<RustArtifactIndexEntry> {
        self.index.values().cloned().collect()
    }

    fn get_by_name(&self, name: &str) -> Option<RustArtifactIndexEntry> {
        self.index.values().find(|e| e.name == name).cloned()
    }
}

#[cfg(test)]
mod sandbox_report_tests {
    use super::{format_sandbox_report, HookAbortMonitor};
    use runtime::HookAbortSignal;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn sandbox_report_renders_expected_fields() {
        let report = format_sandbox_report(&runtime::SandboxStatus::default());
        assert!(report.contains("Sandbox"));
        assert!(report.contains("Enabled"));
        assert!(report.contains("Filesystem mode"));
        assert!(report.contains("Fallback reason"));
    }

    #[test]
    fn hook_abort_monitor_stops_without_aborting() {
        let abort_signal = HookAbortSignal::new();
        let (ready_tx, ready_rx) = mpsc::channel();
        let monitor = HookAbortMonitor::spawn_with_waiter(
            abort_signal.clone(),
            move |stop_rx, abort_signal| {
                ready_tx.send(()).expect("ready signal");
                let _ = stop_rx.recv();
                assert!(!abort_signal.is_aborted());
            },
        );

        ready_rx.recv().expect("waiter should be ready");
        monitor.stop();

        assert!(!abort_signal.is_aborted());
    }

    #[test]
    fn hook_abort_monitor_propagates_interrupt() {
        let abort_signal = HookAbortSignal::new();
        let (done_tx, done_rx) = mpsc::channel();
        let monitor = HookAbortMonitor::spawn_with_waiter(
            abort_signal.clone(),
            move |_stop_rx, abort_signal| {
                abort_signal.abort();
                done_tx.send(()).expect("done signal");
            },
        );

        done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("interrupt should complete");
        monitor.stop();

        assert!(abort_signal.is_aborted());
    }
}
