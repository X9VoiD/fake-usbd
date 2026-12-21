mod client;
mod observe;
mod pcap;

use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use fake_usbd_protocol::{
    BinaryFrame, ClientMessage, DaemonStatus, DisconnectPolicy, Ep0ReplyAction, HexBytes,
    ObserveCategory, ObserveFilter, ServerMessage, TapPayload, encode_hex,
};
use tokio::sync::mpsc;

use crate::client::{
    AutoEp0Mode, Client, ConnectError, DEFAULT_WS_URL, WsEvent, format_binary_frame_ndjson,
    read_profile_file,
};
use crate::observe::{
    ClientFilter, GrepPattern, ObserveStdoutMatcher, ParsedTapLine, format_bus_event,
    format_tap_text, parse_grep_hex, parse_observe_category, parse_tap_line,
};
use crate::pcap::PcapWriter;

#[derive(Debug, Parser, PartialEq, Eq)]
#[command(name = "fake-usbd-cli", about = "WebSocket control client for fake-usbd")]
struct Cli {
    #[arg(long, global = true, default_value = DEFAULT_WS_URL)]
    url: String,

    #[arg(
        long,
        global = true,
        env = "FAKE_USBD_TOKEN",
        hide_env_values = true,
        value_parser = parse_non_empty_token,
        help = "Pre-shared bearer token (prefer FAKE_USBD_TOKEN environment variable)"
    )]
    token: Option<String>,

    #[arg(long, global = true, help = "Emit JSON (single object or NDJSON stream)")]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
enum Command {
    ListUdcs,
    Status,
    Apply {
        profile: PathBuf,
        #[arg(long, conflicts_with = "keep_attached")]
        no_attach: bool,
        #[arg(long)]
        hold: bool,
        #[arg(long, conflicts_with = "no_attach")]
        keep_attached: bool,
        #[arg(long, requires = "hold", conflicts_with = "auto_stall")]
        auto_ack: bool,
        #[arg(long, requires = "hold", conflicts_with = "auto_ack")]
        auto_stall: bool,
    },
    Detach,
    SendEp {
        #[arg(value_parser = parse_ep_addr)]
        ep_addr: u8,
        hex_bytes: HexBytes,
        #[arg(long)]
        zlp: bool,
    },
    SetBuffer {
        buffer_id: String,
        hex_bytes: HexBytes,
    },
    EpHalt {
        #[arg(value_parser = parse_ep_addr)]
        ep_addr: u8,
        #[arg(long, conflicts_with = "wedge")]
        clear: bool,
        #[arg(long, conflicts_with = "clear")]
        wedge: bool,
    },
    Monitor {
        #[arg(long, conflicts_with = "auto_stall")]
        auto_ack: bool,
        #[arg(long, conflicts_with = "auto_ack")]
        auto_stall: bool,
    },
    Shell {
        profile: Option<PathBuf>,
        #[arg(long, conflicts_with = "auto_stall")]
        auto_ack: bool,
        #[arg(long, conflicts_with = "auto_ack")]
        auto_stall: bool,
    },
    Observe {
        #[arg(long, value_delimiter = ',', value_parser = parse_observe_category)]
        category: Vec<ObserveCategory>,
        #[arg(long, value_delimiter = ',', value_parser = parse_ep_addr)]
        ep: Vec<u8>,
        #[arg(long, conflicts_with_all = ["max_payload_bytes", "grep_hex"])]
        metadata_only: bool,
        #[arg(long)]
        max_payload_bytes: Option<u32>,
        #[arg(long)]
        min_len: Option<u32>,
        #[arg(long, value_parser = parse_grep_hex)]
        grep_hex: Option<GrepPattern>,
        #[arg(long, value_delimiter = ',', value_parser = parse_b_request)]
        b_request: Vec<u8>,
        #[arg(long)]
        only_errors: bool,
        #[arg(long)]
        pcap: Option<PathBuf>,
    },
    ToPcap {
        input: PathBuf,
        output: PathBuf,
        #[arg(long, value_delimiter = ',', value_parser = parse_observe_category)]
        category: Vec<ObserveCategory>,
        #[arg(long, value_delimiter = ',', value_parser = parse_ep_addr)]
        ep: Vec<u8>,
        #[arg(long)]
        min_len: Option<u32>,
        #[arg(long, value_parser = parse_grep_hex)]
        grep_hex: Option<GrepPattern>,
        #[arg(long, value_delimiter = ',', value_parser = parse_b_request)]
        b_request: Vec<u8>,
        #[arg(long)]
        only_errors: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HaltMode {
    Set,
    Clear,
    Wedge,
}

#[derive(Debug, PartialEq, Eq)]
enum ShellCommand {
    Status,
    ListUdcs,
    SendEp {
        ep_addr: u8,
        data: HexBytes,
        zlp: bool,
    },
    SetBuffer {
        buffer_id: String,
        data: HexBytes,
    },
    EpHalt {
        ep_addr: u8,
        mode: HaltMode,
    },
    Ep0Ack {
        request_id: u32,
    },
    Ep0Stall {
        request_id: u32,
    },
    Ep0Data {
        request_id: u32,
        data: HexBytes,
        zlp: bool,
    },
    Attach,
    Detach,
    Apply {
        path: PathBuf,
        no_attach: bool,
    },
    Help,
    Quit,
}

enum ShellFlow {
    Continue,
    Quit,
}

fn parse_non_empty_token(value: &str) -> std::result::Result<String, String> {
    if value.is_empty() {
        return Err("token must not be empty".to_owned());
    }
    Ok(value.to_owned())
}

fn parse_u8_value(value: &str, label: &str) -> std::result::Result<u8, String> {
    let trimmed = value.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid hex {label} '{value}'"));
        }
        u8::from_str_radix(hex, 16)
            .map_err(|_| format!("{label} '{value}' out of range (0..=255)"))
    } else {
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("invalid {label} '{value}'"));
        }
        trimmed
            .parse::<u8>()
            .map_err(|_| format!("{label} '{value}' out of range (0..=255)"))
    }
}

fn parse_ep_addr(value: &str) -> std::result::Result<u8, String> {
    parse_u8_value(value, "endpoint address")
}

fn parse_b_request(value: &str) -> std::result::Result<u8, String> {
    parse_u8_value(value, "bRequest")
}

fn parse_u32_decimal(value: &str) -> std::result::Result<u32, String> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid request_id '{value}'"));
    }
    value
        .parse::<u32>()
        .map_err(|_| format!("request_id '{value}' out of range"))
}

fn auto_mode_from_flags(auto_ack: bool, auto_stall: bool) -> AutoEp0Mode {
    if auto_ack {
        AutoEp0Mode::AutoAck
    } else if auto_stall {
        AutoEp0Mode::AutoStall
    } else {
        AutoEp0Mode::None
    }
}

fn halt_mode_from_flags(clear: bool, wedge: bool) -> HaltMode {
    if clear {
        HaltMode::Clear
    } else if wedge {
        HaltMode::Wedge
    } else {
        HaltMode::Set
    }
}

fn tokenize_shell_line(line: &str) -> std::result::Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut chars = line.chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch.is_ascii_whitespace() {
            chars.next();
            continue;
        }

        let mut token = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_ascii_whitespace() {
                break;
            }
            match c {
                '\'' => {
                    chars.next();
                    let mut closed = false;
                    for inner in chars.by_ref() {
                        if inner == '\'' {
                            closed = true;
                            break;
                        }
                        token.push(inner);
                    }
                    if !closed {
                        return Err("unclosed single quote".to_owned());
                    }
                }
                '"' => {
                    chars.next();
                    let mut closed = false;
                    while let Some(inner) = chars.next() {
                        if inner == '"' {
                            closed = true;
                            break;
                        }
                        if inner == '\\'
                            && let Some(&next) = chars.peek()
                            && (next == '"' || next == '\\')
                        {
                            token.push(chars.next().expect("peeked char exists"));
                            continue;
                        }
                        token.push(inner);
                    }
                    if !closed {
                        return Err("unclosed double quote".to_owned());
                    }
                }
                other => {
                    token.push(other);
                    chars.next();
                }
            }
        }
        tokens.push(token);
    }

    Ok(tokens)
}

fn parse_shell_line(line: &str) -> std::result::Result<Option<ShellCommand>, String> {
    let tokens = tokenize_shell_line(line)?;
    let Some((cmd, args)) = tokens.split_first() else {
        return Ok(None);
    };

    let parsed = match cmd.as_str() {
        "status" => {
            ensure_no_args("status", args)?;
            ShellCommand::Status
        }
        "list-udcs" => {
            ensure_no_args("list-udcs", args)?;
            ShellCommand::ListUdcs
        }
        "attach" => {
            ensure_no_args("attach", args)?;
            ShellCommand::Attach
        }
        "detach" => {
            ensure_no_args("detach", args)?;
            ShellCommand::Detach
        }
        "help" => {
            ensure_no_args("help", args)?;
            ShellCommand::Help
        }
        "quit" => {
            ensure_no_args("quit", args)?;
            ShellCommand::Quit
        }
        "send-ep" => parse_shell_send_ep(args)?,
        "set-buffer" => parse_shell_set_buffer(args)?,
        "ep-halt" => parse_shell_ep_halt(args)?,
        "ep0-ack" => {
            let [req_str] = args else {
                return Err("usage: ep0-ack <req_id>".to_owned());
            };
            ShellCommand::Ep0Ack {
                request_id: parse_u32_decimal(req_str)?,
            }
        }
        "ep0-stall" => {
            let [req_str] = args else {
                return Err("usage: ep0-stall <req_id>".to_owned());
            };
            ShellCommand::Ep0Stall {
                request_id: parse_u32_decimal(req_str)?,
            }
        }
        "ep0-data" => parse_shell_ep0_data(args)?,
        "apply" => parse_shell_apply(args)?,
        other => {
            return Err(format!(
                "unknown command '{other}' (type 'help' for available commands)"
            ));
        }
    };

    Ok(Some(parsed))
}

fn ensure_no_args(name: &str, args: &[String]) -> std::result::Result<(), String> {
    if args.is_empty() {
        Ok(())
    } else {
        Err(format!("{name} does not accept arguments"))
    }
}

fn parse_shell_send_ep(args: &[String]) -> std::result::Result<ShellCommand, String> {
    let mut zlp = false;
    let mut positional = Vec::new();
    for arg in args {
        if arg == "--zlp" {
            zlp = true;
        } else if arg.starts_with("--") {
            return Err(format!("unknown flag '{arg}' for send-ep"));
        } else {
            positional.push(arg.as_str());
        }
    }
    match positional.as_slice() {
        [ep_str] => Ok(ShellCommand::SendEp {
            ep_addr: parse_ep_addr(ep_str)?,
            data: HexBytes::default(),
            zlp,
        }),
        [ep_str, hex_str] => Ok(ShellCommand::SendEp {
            ep_addr: parse_ep_addr(ep_str)?,
            data: HexBytes::from_str(hex_str).map_err(|e| format!("invalid hex payload: {e}"))?,
            zlp,
        }),
        _ => Err("usage: send-ep <ep_addr> [hex] [--zlp]".to_owned()),
    }
}

fn parse_shell_set_buffer(args: &[String]) -> std::result::Result<ShellCommand, String> {
    match args {
        [buffer_id] => Ok(ShellCommand::SetBuffer {
            buffer_id: buffer_id.clone(),
            data: HexBytes::default(),
        }),
        [buffer_id, hex_str] => Ok(ShellCommand::SetBuffer {
            buffer_id: buffer_id.clone(),
            data: HexBytes::from_str(hex_str).map_err(|e| format!("invalid hex payload: {e}"))?,
        }),
        _ => Err("usage: set-buffer <id> [hex]".to_owned()),
    }
}

fn parse_shell_ep_halt(args: &[String]) -> std::result::Result<ShellCommand, String> {
    let mut clear = false;
    let mut wedge = false;
    let mut positional = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--clear" => clear = true,
            "--wedge" => wedge = true,
            other if other.starts_with("--") => {
                return Err(format!("unknown flag '{other}' for ep-halt"));
            }
            other => positional.push(other),
        }
    }
    if clear && wedge {
        return Err("--clear and --wedge are mutually exclusive".to_owned());
    }
    let [ep_str] = positional.as_slice() else {
        return Err("usage: ep-halt <ep_addr> [--clear|--wedge]".to_owned());
    };
    Ok(ShellCommand::EpHalt {
        ep_addr: parse_ep_addr(ep_str)?,
        mode: halt_mode_from_flags(clear, wedge),
    })
}

fn parse_shell_ep0_data(args: &[String]) -> std::result::Result<ShellCommand, String> {
    let mut zlp = false;
    let mut positional = Vec::new();
    for arg in args {
        if arg == "--zlp" {
            zlp = true;
        } else if arg.starts_with("--") {
            return Err(format!("unknown flag '{arg}' for ep0-data"));
        } else {
            positional.push(arg.as_str());
        }
    }
    match positional.as_slice() {
        [req_str] => Ok(ShellCommand::Ep0Data {
            request_id: parse_u32_decimal(req_str)?,
            data: HexBytes::default(),
            zlp,
        }),
        [req_str, hex_str] => Ok(ShellCommand::Ep0Data {
            request_id: parse_u32_decimal(req_str)?,
            data: HexBytes::from_str(hex_str).map_err(|e| format!("invalid hex payload: {e}"))?,
            zlp,
        }),
        _ => Err("usage: ep0-data <req_id> [hex] [--zlp]".to_owned()),
    }
}

fn parse_shell_apply(args: &[String]) -> std::result::Result<ShellCommand, String> {
    let mut no_attach = false;
    let mut positional = Vec::new();
    for arg in args {
        if arg == "--no-attach" {
            no_attach = true;
        } else if arg.starts_with("--") {
            return Err(format!("unknown flag '{arg}' for apply"));
        } else {
            positional.push(arg.as_str());
        }
    }
    let [path_str] = positional.as_slice() else {
        return Err("usage: apply <path> [--no-attach]".to_owned());
    };
    Ok(ShellCommand::Apply {
        path: PathBuf::from(path_str),
        no_attach,
    })
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    run(cli).await
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::ListUdcs => {
            let Some(mut client) = connect_or_report(&cli.url, cli.token.as_deref(), true, cli.json).await? else {
                return Ok(ExitCode::FAILURE);
            };
            let reply = client.list_udcs(|ev| handle_interleaved_event(ev, cli.json)).await?;
            let ok = print_one_shot_reply(&reply, cli.json);
            client.close().await?;
            Ok(exit_code(ok))
        }
        Command::Status => {
            let Some(mut client) = connect_or_report(&cli.url, cli.token.as_deref(), true, cli.json).await? else {
                return Ok(ExitCode::FAILURE);
            };
            let reply = client.get_status(|ev| handle_interleaved_event(ev, cli.json)).await?;
            let ok = print_one_shot_reply(&reply, cli.json);
            client.close().await?;
            Ok(exit_code(ok))
        }
        Command::Apply {
            profile: profile_path,
            no_attach,
            hold,
            keep_attached,
            auto_ack,
            auto_stall,
        } => {
            let mut profile = read_profile_file(&profile_path)?;
            if keep_attached {
                profile.disconnect_policy = DisconnectPolicy::KeepAttached;
            }
            let effective_policy = profile.disconnect_policy;
            let attach = !no_attach;

            let Some(mut client) = connect_or_report(&cli.url, cli.token.as_deref(), false, cli.json).await? else {
                return Ok(ExitCode::FAILURE);
            };

            let reply = client
                .configure(profile, attach, |ev| handle_interleaved_event(ev, cli.json))
                .await?;
            let ok = print_one_shot_reply(&reply, cli.json);
            if !ok {
                client.close().await?;
                return Ok(ExitCode::FAILURE);
            }

            if hold {
                let auto_mode = auto_mode_from_flags(auto_ack, auto_stall);
                run_monitor_loop(&mut client, auto_mode, cli.json).await?;
                client.close().await?;
                return Ok(ExitCode::SUCCESS);
            }

            if attach && effective_policy == DisconnectPolicy::Detach {
                eprintln!(
                    "warning: profile disconnect_policy is 'detach'; exiting now will detach the device (use --hold or --keep-attached to keep it active)"
                );
            }

            client.close().await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Detach => {
            let Some(mut client) = connect_or_report(&cli.url, cli.token.as_deref(), false, cli.json).await? else {
                return Ok(ExitCode::FAILURE);
            };
            let reply = client.detach(|ev| handle_interleaved_event(ev, cli.json)).await?;
            let ok = print_one_shot_reply(&reply, cli.json);
            client.close().await?;
            Ok(exit_code(ok))
        }
        Command::SendEp {
            ep_addr,
            hex_bytes,
            zlp,
        } => {
            let Some(mut client) = connect_or_report(&cli.url, cli.token.as_deref(), false, cli.json).await? else {
                return Ok(ExitCode::FAILURE);
            };
            warn_if_detach_policy(client.initial_status());
            let reply = client
                .send_ep_in(ep_addr, hex_bytes.into_vec(), zlp, |ev| {
                    handle_interleaved_event(ev, cli.json)
                })
                .await?;
            let ok = print_one_shot_reply(&reply, cli.json);
            client.close().await?;
            Ok(exit_code(ok))
        }
        Command::SetBuffer {
            buffer_id,
            hex_bytes,
        } => {
            let Some(mut client) = connect_or_report(&cli.url, cli.token.as_deref(), false, cli.json).await? else {
                return Ok(ExitCode::FAILURE);
            };
            warn_if_detach_policy(client.initial_status());
            let reply = client
                .update_buffer(buffer_id, hex_bytes, |ev| {
                    handle_interleaved_event(ev, cli.json)
                })
                .await?;
            let ok = print_one_shot_reply(&reply, cli.json);
            client.close().await?;
            Ok(exit_code(ok))
        }
        Command::EpHalt {
            ep_addr,
            clear,
            wedge,
        } => {
            let Some(mut client) = connect_or_report(&cli.url, cli.token.as_deref(), false, cli.json).await? else {
                return Ok(ExitCode::FAILURE);
            };
            warn_if_detach_policy(client.initial_status());
            let reply = match halt_mode_from_flags(clear, wedge) {
                HaltMode::Set => {
                    client
                        .ep_set_halt(ep_addr, |ev| handle_interleaved_event(ev, cli.json))
                        .await?
                }
                HaltMode::Clear => {
                    client
                        .ep_clear_halt(ep_addr, |ev| handle_interleaved_event(ev, cli.json))
                        .await?
                }
                HaltMode::Wedge => {
                    client
                        .ep_set_wedge(ep_addr, |ev| handle_interleaved_event(ev, cli.json))
                        .await?
                }
            };
            let ok = print_one_shot_reply(&reply, cli.json);
            client.close().await?;
            Ok(exit_code(ok))
        }
        Command::Monitor {
            auto_ack,
            auto_stall,
        } => {
            let auto_mode = auto_mode_from_flags(auto_ack, auto_stall);
            let Some(mut client) = connect_or_report(&cli.url, cli.token.as_deref(), false, cli.json).await? else {
                return Ok(ExitCode::FAILURE);
            };
            print_server_message(client.welcome(), cli.json);
            run_monitor_loop(&mut client, auto_mode, cli.json).await?;
            client.close().await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Shell {
            profile: profile_path,
            auto_ack,
            auto_stall,
        } => {
            let auto_mode = auto_mode_from_flags(auto_ack, auto_stall);
            let startup_profile = match profile_path {
                Some(path) => Some(read_profile_file(&path)?),
                None => None,
            };
            let Some(mut client) = connect_or_report(&cli.url, cli.token.as_deref(), false, cli.json).await? else {
                return Ok(ExitCode::FAILURE);
            };
            print_server_message(client.welcome(), cli.json);

            if let Some(profile) = startup_profile {
                let reply = client
                    .configure(profile, true, |ev| print_event(&ev, cli.json))
                    .await?;
                let ok = print_stream_reply(&reply, cli.json);
                if !ok {
                    client.close().await?;
                    return Ok(ExitCode::FAILURE);
                }
            }

            run_shell_loop(&mut client, auto_mode, cli.json).await?;
            client.close().await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Observe {
            category,
            ep,
            metadata_only,
            max_payload_bytes,
            min_len,
            grep_hex,
            b_request,
            only_errors,
            pcap: pcap_path,
        } => {
            let observe_filter = ObserveFilter {
                categories: (!category.is_empty()).then(|| category.into_iter().collect()),
                endpoints: (!ep.is_empty()).then(|| ep.into_iter().collect()),
                include_payload: !metadata_only,
                max_payload_bytes,
            };
            let client_filter = ClientFilter {
                categories: None,
                endpoints: None,
                min_len,
                grep_hex: grep_hex.map(|pattern| pattern.0),
                b_requests: (!b_request.is_empty()).then(|| b_request.into_iter().collect()),
                only_errors,
            };

            let Some(mut client) =
                connect_observe_or_report(&cli.url, cli.token.as_deref(), observe_filter, cli.json)
                    .await?
            else {
                return Ok(ExitCode::FAILURE);
            };

            let mut pcap_writer = match pcap_path {
                Some(path) => {
                    if metadata_only {
                        eprintln!(
                            "warning: --pcap with --metadata-only omits packet payload bytes"
                        );
                    }
                    if max_payload_bytes.is_some() {
                        eprintln!(
                            "warning: --pcap with --max-payload-bytes truncates packet payload bytes"
                        );
                    }
                    let file = File::create(&path).with_context(|| {
                        format!("failed to create pcap file '{}'", path.display())
                    })?;
                    let mut writer = PcapWriter::new(BufWriter::new(file), true)
                        .with_context(|| format!("failed to initialize '{}'", path.display()))?;
                    writer.seed_from_status(client.initial_status());
                    Some(writer)
                }
                None => None,
            };

            let loop_res = run_observe_loop(
                &mut client,
                &client_filter,
                pcap_writer.as_mut(),
                cli.json,
            )
            .await;

            let finish_res = match pcap_writer.as_mut() {
                Some(writer) => writer.finish(),
                None => Ok(()),
            };
            let _ = client.close().await;
            finish_res.context("failed to finalize pcap output")?;
            loop_res?;
            Ok(ExitCode::SUCCESS)
        }
        Command::ToPcap {
            input,
            output,
            category,
            ep,
            min_len,
            grep_hex,
            b_request,
            only_errors,
        } => {
            let filter = ClientFilter {
                categories: (!category.is_empty()).then(|| category.into_iter().collect()),
                endpoints: (!ep.is_empty()).then(|| ep.into_iter().collect()),
                min_len,
                grep_hex: grep_hex.map(|pattern| pattern.0),
                b_requests: (!b_request.is_empty()).then(|| b_request.into_iter().collect()),
                only_errors,
            };
            let (packets_written, records_skipped) = run_to_pcap(&input, &output, &filter)?;
            if cli.json {
                emit_stdout_line(
                    &serde_json::json!({
                        "packets_written": packets_written,
                        "records_skipped": records_skipped,
                    })
                    .to_string(),
                );
            } else {
                eprintln!(
                    "wrote {packets_written} packet(s), skipped {records_skipped} record(s)"
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

async fn connect_or_report(
    url: &str,
    token: Option<&str>,
    read_only: bool,
    json: bool,
) -> Result<Option<Client>> {
    handle_connect_result(Client::connect(url, token, read_only).await, json)
}

async fn connect_observe_or_report(
    url: &str,
    token: Option<&str>,
    filter: ObserveFilter,
    json: bool,
) -> Result<Option<Client>> {
    handle_connect_result(Client::connect_observe(url, token, filter).await, json)
}

fn handle_connect_result(
    result: std::result::Result<Client, ConnectError>,
    json: bool,
) -> Result<Option<Client>> {
    match result {
        Ok(client) => Ok(Some(client)),
        Err(ConnectError::Rejected(err_msg)) => {
            if json {
                emit_stdout_line(&serde_json::to_string(&err_msg).expect("serializable"));
            } else {
                eprintln!("{}", format_server_message(&err_msg));
            }
            Ok(None)
        }
        Err(ConnectError::Other(err)) => Err(err),
    }
}

async fn run_observe_loop(
    client: &mut Client,
    filter: &ClientFilter,
    mut pcap_writer: Option<&mut PcapWriter<BufWriter<File>>>,
    json: bool,
) -> Result<()> {
    if json {
        let line = serde_json::to_string(client.welcome()).expect("server message is serializable");
        if !try_emit_stdout_line(&line)? {
            return Ok(());
        }
    }

    let mut base_mono_us: Option<u64> = None;
    let mut stdout_matcher = ObserveStdoutMatcher::default();

    loop {
        tokio::select! {
            event = client.next_event() => {
                match event? {
                    Some(WsEvent::Text(ServerMessage::Tap { record })) => {
                        let base = *base_mono_us.get_or_insert(record.mono_us);
                        if let Some(writer) = pcap_writer.as_deref_mut() {
                            writer.process_record(&record, filter)?;
                        }
                        if let TapPayload::Dropped { count } = record.payload {
                            if json {
                                let msg = ServerMessage::Tap { record };
                                let line = serde_json::to_string(&msg).expect("tap record is serializable");
                                if !try_emit_stdout_line(&line)? {
                                    break;
                                }
                            } else {
                                eprintln!("warning: dropped {count} tap record(s)");
                            }
                        } else if stdout_matcher.should_emit(&record, filter) {
                            let line = if json {
                                let msg = ServerMessage::Tap { record };
                                serde_json::to_string(&msg).expect("tap record is serializable")
                            } else {
                                format_tap_text(&record, base)
                            };
                            if !try_emit_stdout_line(&line)? {
                                break;
                            }
                        }
                    }
                    Some(WsEvent::Text(other)) => {
                        if let ServerMessage::Error { .. } = &other {
                            eprintln!("{}", format_server_message(&other));
                        } else if !json {
                            eprintln!("warning: ignoring unexpected message: {}", format_server_message(&other));
                        }
                    }
                    Some(WsEvent::Binary(frame)) => {
                        eprintln!("warning: ignoring unexpected binary frame: {frame:?}");
                    }
                    None => {
                        eprintln!("connection closed by server");
                        break;
                    }
                }
            }
            sig = tokio::signal::ctrl_c() => {
                sig.context("failed to listen for Ctrl+C")?;
                break;
            }
        }
    }

    Ok(())
}

fn run_to_pcap(input: &Path, output: &Path, filter: &ClientFilter) -> Result<(u64, u64)> {
    let in_file = if input.as_os_str() == "-" {
        None
    } else {
        if output.exists()
            && let (Ok(in_canon), Ok(out_canon)) = (std::fs::canonicalize(input), std::fs::canonicalize(output))
            && in_canon == out_canon
        {
            anyhow::bail!(
                "input '{}' and output '{}' refer to the same file",
                input.display(),
                output.display()
            );
        }
        Some(
            File::open(input)
                .with_context(|| format!("failed to open input '{}'", input.display()))?,
        )
    };

    let file = File::create(output)
        .with_context(|| format!("failed to create pcap file '{}'", output.display()))?;
    let mut writer = PcapWriter::new(BufWriter::new(file), false)
        .with_context(|| format!("failed to initialize '{}'", output.display()))?;

    let (packets_written, records_skipped) = if let Some(in_file) = in_file {
        convert_ndjson_to_pcap(BufReader::new(in_file), &mut writer, filter)?
    } else {
        let stdin = io::stdin();
        convert_ndjson_to_pcap(stdin.lock(), &mut writer, filter)?
    };

    writer
        .finish()
        .with_context(|| format!("failed to finalize '{}'", output.display()))?;
    Ok((packets_written, records_skipped))
}

fn convert_ndjson_to_pcap<R: BufRead, W: Write>(
    mut reader: R,
    writer: &mut PcapWriter<W>,
    filter: &ClientFilter,
) -> Result<(u64, u64)> {
    let mut line = String::new();
    let mut line_no = 0usize;
    let mut records_skipped = 0u64;

    loop {
        line.clear();
        let next_line_no = line_no + 1;
        let bytes_read = reader
            .read_line(&mut line)
            .with_context(|| format!("line {next_line_no}: failed to read input"))?;
        if bytes_read == 0 {
            break;
        }
        line_no = next_line_no;

        match parse_tap_line(&line, line_no)? {
            ParsedTapLine::Welcome(status) | ParsedTapLine::Status(status) => {
                writer.seed_from_status(&status);
            }
            ParsedTapLine::Tap(record) => {
                if !writer.process_record(&record, filter)? {
                    records_skipped += 1;
                }
            }
            ParsedTapLine::Ignored => {}
        }
    }

    Ok((writer.packets_written(), records_skipped))
}

async fn run_monitor_loop(
    client: &mut Client,
    auto_mode: AutoEp0Mode,
    json: bool,
) -> Result<()> {
    loop {
        tokio::select! {
            event = client.next_event() => {
                match event? {
                    Some(ws_event) => {
                        print_event(&ws_event, json);
                        if let WsEvent::Binary(BinaryFrame::Ep0Request {
                            request_id,
                            expect_reply,
                            setup,
                            ..
                        }) = ws_event
                        {
                            client.send_auto_reply(auto_mode, request_id, expect_reply, setup).await?;
                        }
                    }
                    None => {
                        eprintln!("connection closed by server");
                        break;
                    }
                }
            }
            sig = tokio::signal::ctrl_c() => {
                sig.context("failed to listen for Ctrl+C")?;
                break;
            }
        }
    }
    Ok(())
}

async fn run_shell_loop(
    client: &mut Client,
    auto_mode: AutoEp0Mode,
    json: bool,
) -> Result<()> {
    let (line_tx, mut line_rx) = mpsc::channel::<String>(32);
    std::thread::Builder::new()
        .name("fake-usbd-shell-stdin".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            let mut buf = String::new();
            loop {
                buf.clear();
                match reader.read_line(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        if line_tx.blocking_send(buf.clone()).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        eprintln!("stdin read error: {err}");
                        break;
                    }
                }
            }
        })
        .context("failed to spawn stdin reader thread")?;

    if !json {
        print_prompt();
    }

    loop {
        tokio::select! {
            event = client.next_event() => {
                match event? {
                    Some(ws_event) => {
                        print_event(&ws_event, json);
                        if let WsEvent::Binary(BinaryFrame::Ep0Request {
                            request_id,
                            expect_reply,
                            setup,
                            ..
                        }) = ws_event
                        {
                            client.send_auto_reply(auto_mode, request_id, expect_reply, setup).await?;
                        }
                    }
                    None => {
                        eprintln!("connection closed by server");
                        break;
                    }
                }
            }
            maybe_line = line_rx.recv() => {
                let Some(raw_line) = maybe_line else {
                    break;
                };
                match handle_shell_line(client, &raw_line, json).await? {
                    ShellFlow::Continue => {
                        if !json {
                            print_prompt();
                        }
                    }
                    ShellFlow::Quit => break,
                }
            }
            sig = tokio::signal::ctrl_c() => {
                sig.context("failed to listen for Ctrl+C")?;
                break;
            }
        }
    }

    Ok(())
}

async fn handle_shell_line(client: &mut Client, raw_line: &str, json: bool) -> Result<ShellFlow> {
    let cmd = match parse_shell_line(raw_line) {
        Ok(Some(cmd)) => cmd,
        Ok(None) => return Ok(ShellFlow::Continue),
        Err(err) => {
            eprintln!("error: {err}");
            return Ok(ShellFlow::Continue);
        }
    };

    match cmd {
        ShellCommand::Status => {
            let request_id = Some(client.alloc_request_id());
            client.send_json(&ClientMessage::GetStatus { request_id }).await?;
        }
        ShellCommand::ListUdcs => {
            let request_id = Some(client.alloc_request_id());
            client.send_json(&ClientMessage::ListUdcs { request_id }).await?;
        }
        ShellCommand::SendEp { ep_addr, data, zlp } => {
            let request_id = client.alloc_request_id();
            let frame = BinaryFrame::EpInData {
                ep_addr,
                request_id,
                zero: zlp,
                data: data.into_vec(),
            };
            match frame.encode() {
                Ok(bytes) => client.send_encoded_binary(bytes).await?,
                Err(err) => eprintln!("error: {err}"),
            }
        }
        ShellCommand::SetBuffer { buffer_id, data } => {
            let request_id = Some(client.alloc_request_id());
            client
                .send_json(&ClientMessage::UpdateBuffer {
                    request_id,
                    buffer_id,
                    data,
                })
                .await?;
        }
        ShellCommand::EpHalt { ep_addr, mode } => {
            let request_id = Some(client.alloc_request_id());
            let msg = match mode {
                HaltMode::Set => ClientMessage::EpSetHalt { request_id, ep_addr },
                HaltMode::Clear => ClientMessage::EpClearHalt { request_id, ep_addr },
                HaltMode::Wedge => ClientMessage::EpSetWedge { request_id, ep_addr },
            };
            client.send_json(&msg).await?;
        }
        ShellCommand::Ep0Ack { request_id } => {
            client
                .send_json(&ClientMessage::Ep0Response {
                    request_id,
                    action: Ep0ReplyAction::Ack,
                })
                .await?;
        }
        ShellCommand::Ep0Stall { request_id } => {
            client
                .send_json(&ClientMessage::Ep0Response {
                    request_id,
                    action: Ep0ReplyAction::Stall,
                })
                .await?;
        }
        ShellCommand::Ep0Data {
            request_id,
            data,
            zlp,
        } => {
            let frame = BinaryFrame::Ep0InData {
                request_id,
                zero: zlp,
                data: data.into_vec(),
            };
            match frame.encode() {
                Ok(bytes) => client.send_encoded_binary(bytes).await?,
                Err(err) => eprintln!("error: {err}"),
            }
        }
        ShellCommand::Attach => {
            let request_id = Some(client.alloc_request_id());
            client.send_json(&ClientMessage::Attach { request_id }).await?;
        }
        ShellCommand::Detach => {
            let request_id = Some(client.alloc_request_id());
            client.send_json(&ClientMessage::Detach { request_id }).await?;
        }
        ShellCommand::Apply { path, no_attach } => match read_profile_file(&path) {
            Ok(profile) => {
                let request_id = Some(client.alloc_request_id());
                client
                    .send_json(&ClientMessage::Configure {
                        request_id,
                        profile,
                        attach: !no_attach,
                    })
                    .await?;
            }
            Err(err) => {
                eprintln!("error: {err:#}");
            }
        },
        ShellCommand::Help => {
            let help = shell_help_text();
            if json {
                eprint!("{help}");
            } else {
                print!("{help}");
                let _ = io::stdout().flush();
            }
        }
        ShellCommand::Quit => return Ok(ShellFlow::Quit),
    }

    Ok(ShellFlow::Continue)
}

fn shell_help_text() -> &'static str {
    concat!(
        "Commands:\n",
        "  status\n",
        "  list-udcs\n",
        "  send-ep <ep_addr> [hex] [--zlp]\n",
        "  set-buffer <id> [hex]\n",
        "  ep-halt <ep_addr> [--clear|--wedge]\n",
        "  ep0-ack <req_id>\n",
        "  ep0-stall <req_id>\n",
        "  ep0-data <req_id> [hex] [--zlp]\n",
        "  attach\n",
        "  detach\n",
        "  apply <path> [--no-attach]\n",
        "  help\n",
        "  quit\n",
    )
}

fn exit_code(ok: bool) -> ExitCode {
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn warn_if_detach_policy(status: &DaemonStatus) {
    if status.disconnect_policy == DisconnectPolicy::Detach {
        eprintln!(
            "warning: daemon disconnect_policy is 'detach'; disconnecting on exit will detach the device"
        );
    }
}

fn handle_interleaved_event(event: WsEvent, json: bool) {
    if !json {
        print_event(&event, false);
    }
}

fn print_one_shot_reply(msg: &ServerMessage, json: bool) -> bool {
    let ok = is_reply_ok(msg);
    if json {
        emit_stdout_line(&serde_json::to_string(msg).expect("server message is serializable"));
    } else if ok {
        emit_stdout_line(&format_server_message(msg));
        if let ServerMessage::Configured { warnings, .. } = msg {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
        }
    } else {
        eprintln!("{}", format_server_message(msg));
    }
    ok
}

fn print_stream_reply(msg: &ServerMessage, json: bool) -> bool {
    let ok = is_reply_ok(msg);
    print_server_message(msg, json);
    if !json && let ServerMessage::Configured { warnings, .. } = msg {
        for warning in warnings {
            eprintln!("warning: {warning}");
        }
    }
    ok
}

fn is_reply_ok(msg: &ServerMessage) -> bool {
    match msg {
        ServerMessage::Error { .. } => false,
        ServerMessage::EpWriteResult { ok, .. } => *ok,
        _ => true,
    }
}

fn print_event(event: &WsEvent, json: bool) {
    match event {
        WsEvent::Text(msg) => print_server_message(msg, json),
        WsEvent::Binary(frame) => {
            if json {
                if let Some(line) = format_binary_frame_ndjson(frame) {
                    emit_stdout_line(&line);
                } else {
                    eprintln!("warning: ignoring unexpected binary frame: {frame:?}");
                }
            } else {
                emit_stdout_line(&format_binary_frame(frame));
            }
        }
    }
}

fn print_server_message(msg: &ServerMessage, json: bool) {
    if json {
        emit_stdout_line(&serde_json::to_string(msg).expect("server message is serializable"));
    } else {
        emit_stdout_line(&format_server_message(msg));
    }
}

fn emit_stdout_line(line: &str) {
    let _ = try_emit_stdout_line(line);
}

fn try_emit_stdout_line(line: &str) -> io::Result<bool> {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    match writeln!(handle, "{line}").and_then(|()| handle.flush()) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err),
    }
}

fn print_prompt() {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    let _ = write!(handle, "fake-usbd> ");
    let _ = handle.flush();
}

fn format_status_summary(status: &DaemonStatus) -> String {
    let mut out = format!(
        "state={:?} disconnect_policy={:?}",
        status.state, status.disconnect_policy
    );
    if let Some(profile) = &status.active_profile {
        out.push_str(&format!(" active_profile={profile}"));
    }
    if let Some(cfg) = status.active_config {
        out.push_str(&format!(" active_config={cfg}"));
    }
    if !status.active_alt_settings.is_empty() {
        out.push_str(&format!(" alt_settings={:?}", status.active_alt_settings));
    }
    if let Some(err) = &status.error {
        out.push_str(&format!(" error={err}"));
    }
    for ep in &status.resolved_endpoints {
        out.push_str(&format!(
            "\n  ep 0x{:02x} {:?} max_pkt={} cfg={} if={} alt={} hw={} halted={} wedged={}",
            ep.ep_addr,
            ep.transfer,
            ep.max_packet_size,
            ep.config_value,
            ep.interface,
            ep.alt_setting,
            ep.hw_name,
            ep.halted,
            ep.wedged
        ));
    }
    out
}

fn format_server_message(msg: &ServerMessage) -> String {
    match msg {
        ServerMessage::Welcome {
            protocol_version,
            daemon_version,
            auth_required,
            role,
            status,
        } => format!(
            "welcome role={role:?} daemon={daemon_version} protocol=v{protocol_version} auth_required={auth_required} {}",
            format_status_summary(status)
        ),
        ServerMessage::CommandAck {
            request_id,
            command,
        } => match request_id {
            Some(id) => format!("ack {command} (req {id})"),
            None => format!("ack {command}"),
        },
        ServerMessage::Udcs { udcs, .. } => {
            if udcs.is_empty() {
                "no UDCs found".to_owned()
            } else {
                udcs.iter()
                    .map(|u| format!("{} {}", u.driver_name, u.device_name))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        ServerMessage::Status { status, .. } => format_status_summary(status),
        ServerMessage::Configured {
            request_id,
            warnings,
        } => {
            let mut line = match request_id {
                Some(id) => format!("configured (req {id})"),
                None => "configured".to_owned(),
            };
            if !warnings.is_empty() {
                line.push_str(&format!(" ({} warning(s))", warnings.len()));
            }
            line
        }
        ServerMessage::UsbEvent { event } => format_bus_event(event),
        ServerMessage::EpWriteResult {
            ep_addr,
            request_id,
            ok,
            bytes_written,
            error,
        } => match error {
            Some(err) => format!(
                "ep_write ep=0x{ep_addr:02x} req={request_id} ok={ok} bytes={bytes_written} error={err}"
            ),
            None => format!(
                "ep_write ep=0x{ep_addr:02x} req={request_id} ok={ok} bytes={bytes_written}"
            ),
        },
        ServerMessage::Error {
            code,
            message,
            request_id,
        } => match request_id {
            Some(id) => format!("error [{code:?}] (req {id}): {message}"),
            None => format!("error [{code:?}]: {message}"),
        },
        ServerMessage::Tap { record } => format_tap_text(record, record.mono_us),
    }
}

fn format_binary_frame(frame: &BinaryFrame) -> String {
    match frame {
        BinaryFrame::EpOutData { ep_addr, data } => format!(
            "ep_out ep=0x{ep_addr:02x} len={} data={}",
            data.len(),
            encode_hex(data)
        ),
        BinaryFrame::Ep0Request {
            request_id,
            expect_reply,
            timeout_ms,
            setup,
            out_data,
        } => format!(
            "ep0_req id={request_id} expect_reply={expect_reply} timeout_ms={timeout_ms} bmRequestType=0x{:02x} bRequest=0x{:02x} wValue=0x{:04x} wIndex=0x{:04x} wLength={} data={}",
            setup.bm_request_type,
            setup.b_request,
            setup.w_value,
            setup.w_index,
            setup.w_length,
            encode_hex(out_data)
        ),
        other => format!("binary {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_cli(args: &[&str]) -> std::result::Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    #[test]
    fn cli_rejects_empty_token() {
        assert!(parse_cli(&["fake-usbd-cli", "--token", "", "status"]).is_err());
        assert!(parse_cli(&["fake-usbd-cli", "status", "--token", ""]).is_err());
    }

    #[test]
    fn cli_parses_global_flags_and_defaults() {
        let default_cli = parse_cli(&["fake-usbd-cli", "list-udcs"]).unwrap();
        assert_eq!(default_cli.url, "ws://127.0.0.1:8080");
        assert_eq!(default_cli.token, None);
        assert!(!default_cli.json);
        assert_eq!(default_cli.command, Command::ListUdcs);

        let custom = parse_cli(&[
            "fake-usbd-cli",
            "status",
            "--url",
            "ws://10.0.0.2:9000",
            "--token",
            "secret",
            "--json",
        ])
        .unwrap();
        assert_eq!(custom.url, "ws://10.0.0.2:9000");
        assert_eq!(custom.token.as_deref(), Some("secret"));
        assert!(custom.json);
        assert_eq!(custom.command, Command::Status);
    }

    #[test]
    fn cli_parses_decimal_and_hex_ep_addr_and_empty_hex() {
        let dec = parse_cli(&["fake-usbd-cli", "send-ep", "129", "01 02", "--zlp"]).unwrap();
        assert_eq!(
            dec.command,
            Command::SendEp {
                ep_addr: 0x81,
                hex_bytes: HexBytes(vec![0x01, 0x02]),
                zlp: true,
            }
        );

        let hex_lower = parse_cli(&["fake-usbd-cli", "send-ep", "0x81", ""]).unwrap();
        assert_eq!(
            hex_lower.command,
            Command::SendEp {
                ep_addr: 0x81,
                hex_bytes: HexBytes(vec![]),
                zlp: false,
            }
        );

        let hex_upper = parse_cli(&["fake-usbd-cli", "ep-halt", "0X02", "--clear"]).unwrap();
        assert_eq!(
            hex_upper.command,
            Command::EpHalt {
                ep_addr: 0x02,
                clear: true,
                wedge: false,
            }
        );

        assert!(parse_cli(&["fake-usbd-cli", "ep-halt", "0x"]).is_err());
        assert!(parse_cli(&["fake-usbd-cli", "ep-halt", "256"]).is_err());
        assert!(parse_cli(&["fake-usbd-cli", "ep-halt", "-1"]).is_err());
        assert!(parse_cli(&["fake-usbd-cli", "ep-halt", "+1"]).is_err());
    }

    #[test]
    fn cli_enforces_mutual_exclusions_and_hold_requirements() {
        assert!(parse_cli(&[
            "fake-usbd-cli",
            "apply",
            "p.json",
            "--no-attach",
            "--keep-attached"
        ])
        .is_err());
        assert!(parse_cli(&["fake-usbd-cli", "apply", "p.json", "--auto-ack"]).is_err());
        assert!(parse_cli(&["fake-usbd-cli", "apply", "p.json", "--auto-stall"]).is_err());
        assert!(parse_cli(&[
            "fake-usbd-cli",
            "apply",
            "p.json",
            "--hold",
            "--auto-ack",
            "--auto-stall"
        ])
        .is_err());
        assert!(parse_cli(&[
            "fake-usbd-cli",
            "ep-halt",
            "0x81",
            "--clear",
            "--wedge"
        ])
        .is_err());
        assert!(parse_cli(&["fake-usbd-cli", "monitor", "--auto-ack", "--auto-stall"]).is_err());
        assert!(parse_cli(&["fake-usbd-cli", "shell", "--auto-ack", "--auto-stall"]).is_err());

        let valid_apply = parse_cli(&[
            "fake-usbd-cli",
            "apply",
            "p.json",
            "--hold",
            "--keep-attached",
            "--auto-ack",
        ])
        .unwrap();
        assert_eq!(
            valid_apply.command,
            Command::Apply {
                profile: PathBuf::from("p.json"),
                no_attach: false,
                hold: true,
                keep_attached: true,
                auto_ack: true,
                auto_stall: false,
            }
        );

        let shell_no_profile = parse_cli(&["fake-usbd-cli", "shell"]).unwrap();
        assert_eq!(
            shell_no_profile.command,
            Command::Shell {
                profile: None,
                auto_ack: false,
                auto_stall: false,
            }
        );
    }

    #[test]
    fn shell_parses_all_supported_commands() {
        assert_eq!(parse_shell_line("   \t\n").unwrap(), None);
        assert_eq!(parse_shell_line("status").unwrap(), Some(ShellCommand::Status));
        assert_eq!(
            parse_shell_line("list-udcs").unwrap(),
            Some(ShellCommand::ListUdcs)
        );
        assert_eq!(
            parse_shell_line("send-ep 0x81").unwrap(),
            Some(ShellCommand::SendEp {
                ep_addr: 0x81,
                data: HexBytes(vec![]),
                zlp: false,
            })
        );
        assert_eq!(
            parse_shell_line("send-ep 129 \"01 02\" --zlp").unwrap(),
            Some(ShellCommand::SendEp {
                ep_addr: 0x81,
                data: HexBytes(vec![0x01, 0x02]),
                zlp: true,
            })
        );
        assert_eq!(
            parse_shell_line("send-ep 0x81 --zlp \"\"").unwrap(),
            Some(ShellCommand::SendEp {
                ep_addr: 0x81,
                data: HexBytes(vec![]),
                zlp: true,
            })
        );
        assert_eq!(
            parse_shell_line("set-buffer leds").unwrap(),
            Some(ShellCommand::SetBuffer {
                buffer_id: "leds".to_owned(),
                data: HexBytes(vec![]),
            })
        );
        assert_eq!(
            parse_shell_line("set-buffer leds 0x0a").unwrap(),
            Some(ShellCommand::SetBuffer {
                buffer_id: "leds".to_owned(),
                data: HexBytes(vec![0x0A]),
            })
        );
        assert_eq!(
            parse_shell_line("ep-halt 0x81").unwrap(),
            Some(ShellCommand::EpHalt {
                ep_addr: 0x81,
                mode: HaltMode::Set,
            })
        );
        assert_eq!(
            parse_shell_line("ep-halt 0X02 --clear").unwrap(),
            Some(ShellCommand::EpHalt {
                ep_addr: 0x02,
                mode: HaltMode::Clear,
            })
        );
        assert_eq!(
            parse_shell_line("ep-halt 2 --wedge").unwrap(),
            Some(ShellCommand::EpHalt {
                ep_addr: 0x02,
                mode: HaltMode::Wedge,
            })
        );
        assert_eq!(
            parse_shell_line("ep0-ack 12").unwrap(),
            Some(ShellCommand::Ep0Ack { request_id: 12 })
        );
        assert_eq!(
            parse_shell_line("ep0-stall 13").unwrap(),
            Some(ShellCommand::Ep0Stall { request_id: 13 })
        );
        assert_eq!(
            parse_shell_line("ep0-data 14 aabb --zlp").unwrap(),
            Some(ShellCommand::Ep0Data {
                request_id: 14,
                data: HexBytes(vec![0xAA, 0xBB]),
                zlp: true,
            })
        );
        assert_eq!(
            parse_shell_line("ep0-data 15").unwrap(),
            Some(ShellCommand::Ep0Data {
                request_id: 15,
                data: HexBytes(vec![]),
                zlp: false,
            })
        );
        assert_eq!(parse_shell_line("attach").unwrap(), Some(ShellCommand::Attach));
        assert_eq!(parse_shell_line("detach").unwrap(), Some(ShellCommand::Detach));
        assert_eq!(
            parse_shell_line("apply C:\\profiles\\hid.json --no-attach").unwrap(),
            Some(ShellCommand::Apply {
                path: PathBuf::from(r"C:\profiles\hid.json"),
                no_attach: true,
            })
        );
        assert_eq!(
            parse_shell_line("apply \"C:\\my profiles\\hid.json\"").unwrap(),
            Some(ShellCommand::Apply {
                path: PathBuf::from(r"C:\my profiles\hid.json"),
                no_attach: false,
            })
        );
        assert_eq!(parse_shell_line("help").unwrap(), Some(ShellCommand::Help));
        assert_eq!(parse_shell_line("quit").unwrap(), Some(ShellCommand::Quit));
    }

    #[test]
    fn shell_rejects_invalid_commands_and_flags() {
        assert!(parse_shell_line("unknown-cmd").is_err());
        assert!(parse_shell_line("status extra").is_err());
        assert!(parse_shell_line("ep-halt 0x81 --clear --wedge").is_err());
        assert!(parse_shell_line("send-ep 0x81 \"01 02").is_err());
        assert!(parse_shell_line("send-ep 0x81 01 02").is_err());
        assert!(parse_shell_line("ep0-ack abc").is_err());
        assert!(parse_shell_line("ep0-data").is_err());
        assert!(parse_shell_line("apply").is_err());
        assert!(parse_shell_line("apply a.json --bad-flag").is_err());
    }

    #[test]
    fn cli_parses_observe_flags_and_enforces_conflicts() {
        let parsed = parse_cli(&[
            "fake-usbd-cli",
            "--json",
            "observe",
            "--category",
            "ep0,ep_in",
            "--category",
            "ep_out",
            "--ep",
            "0x81,0x02",
            "--ep",
            "128",
            "--max-payload-bytes",
            "64",
            "--min-len",
            "2",
            "--grep-hex",
            "de ad",
            "--b-request",
            "0x06,9",
            "--only-errors",
            "--pcap",
            "cap.pcap",
        ])
        .unwrap();
        assert!(parsed.json);
        assert_eq!(
            parsed.command,
            Command::Observe {
                category: vec![
                    ObserveCategory::Ep0,
                    ObserveCategory::EpIn,
                    ObserveCategory::EpOut,
                ],
                ep: vec![0x81, 0x02, 0x80],
                metadata_only: false,
                max_payload_bytes: Some(64),
                min_len: Some(2),
                grep_hex: Some(GrepPattern(vec![0xDE, 0xAD])),
                b_request: vec![0x06, 9],
                only_errors: true,
                pcap: Some(PathBuf::from("cap.pcap")),
            }
        );

        let metadata_only = parse_cli(&["fake-usbd-cli", "observe", "--metadata-only"]).unwrap();
        assert_eq!(
            metadata_only.command,
            Command::Observe {
                category: vec![],
                ep: vec![],
                metadata_only: true,
                max_payload_bytes: None,
                min_len: None,
                grep_hex: None,
                b_request: vec![],
                only_errors: false,
                pcap: None,
            }
        );

        assert!(
            parse_cli(&[
                "fake-usbd-cli",
                "observe",
                "--metadata-only",
                "--max-payload-bytes",
                "32",
            ])
            .is_err()
        );
        assert!(
            parse_cli(&[
                "fake-usbd-cli",
                "observe",
                "--metadata-only",
                "--grep-hex",
                "aa",
            ])
            .is_err()
        );
        assert!(parse_cli(&["fake-usbd-cli", "observe", "--grep-hex", ""]).is_err());
        assert!(parse_cli(&["fake-usbd-cli", "observe", "--category", "invalid"]).is_err());
        assert!(parse_cli(&["fake-usbd-cli", "observe", "--b-request", "256"]).is_err());
    }

    #[test]
    fn cli_parses_to_pcap_with_stdin_and_filters() {
        let parsed = parse_cli(&[
            "fake-usbd-cli",
            "to-pcap",
            "-",
            "out.pcap",
            "--category",
            "ep_in,ep_out",
            "--ep",
            "0x81",
            "--min-len",
            "1",
            "--grep-hex",
            "0102",
            "--b-request",
            "0x09",
            "--only-errors",
        ])
        .unwrap();
        assert_eq!(
            parsed.command,
            Command::ToPcap {
                input: PathBuf::from("-"),
                output: PathBuf::from("out.pcap"),
                category: vec![ObserveCategory::EpIn, ObserveCategory::EpOut],
                ep: vec![0x81],
                min_len: Some(1),
                grep_hex: Some(GrepPattern(vec![0x01, 0x02])),
                b_request: vec![0x09],
                only_errors: true,
            }
        );
        assert!(parse_cli(&["fake-usbd-cli", "to-pcap", "-", "out.pcap", "--grep-hex", ""]).is_err());
    }

    #[test]
    fn convert_ndjson_to_pcap_seeds_state_and_reports_malformed_line_number() {
        let status = DaemonStatus {
            active_config: Some(1),
            resolved_endpoints: vec![fake_usbd_protocol::ResolvedEndpoint {
                ep_addr: 0x81,
                config_value: 1,
                interface: 0,
                alt_setting: 0,
                transfer: fake_usbd_protocol::EpTransfer::Interrupt,
                max_packet_size: 8,
                hw_name: "ep1".to_owned(),
                halted: false,
                wedged: false,
            }],
            ..DaemonStatus::default()
        };
        let welcome = serde_json::to_string(&ServerMessage::Welcome {
            protocol_version: fake_usbd_protocol::PROTOCOL_VERSION,
            daemon_version: "0.1.0".to_owned(),
            auth_required: false,
            role: fake_usbd_protocol::ClientRole::Observer,
            status,
        })
        .unwrap();
        let submit = serde_json::to_string(&fake_usbd_protocol::TapRecord {
            seq: 1,
            ts_unix_ms: 1_000,
            mono_us: 100,
            payload: TapPayload::EpInSubmit {
                ep_addr: 0x81,
                request_id: 1,
                zero: false,
                data: HexBytes(vec![0xDE, 0xAD]),
                data_len: 2,
                truncated: false,
            },
        })
        .unwrap();
        let complete = serde_json::to_string(&ServerMessage::Tap {
            record: fake_usbd_protocol::TapRecord {
                seq: 2,
                ts_unix_ms: 1_001,
                mono_us: 200,
                payload: TapPayload::EpInComplete {
                    ep_addr: 0x81,
                    request_id: 1,
                    ok: true,
                    bytes_written: 2,
                    error: None,
                },
            },
        })
        .unwrap();
        let dropped = serde_json::to_string(&fake_usbd_protocol::TapRecord {
            seq: 0,
            ts_unix_ms: 1_002,
            mono_us: 300,
            payload: TapPayload::Dropped { count: 4 },
        })
        .unwrap();

        let input = format!("{welcome}\n\n{submit}\n{complete}\n{dropped}\n");
        let mut out = Vec::new();
        let mut writer = PcapWriter::new(&mut out, false).unwrap();
        let filter = ClientFilter {
            grep_hex: Some(vec![0xDE, 0xAD]),
            ..ClientFilter::default()
        };
        let (written, skipped) =
            convert_ndjson_to_pcap(io::Cursor::new(input.as_bytes()), &mut writer, &filter)
                .unwrap();
        writer.finish().unwrap();

        assert_eq!(written, 2);
        assert_eq!(skipped, 1);

        let bad_input = format!("{welcome}\n{submit}\n{{bad\n");
        let mut bad_out = Vec::new();
        let mut bad_writer = PcapWriter::new(&mut bad_out, false).unwrap();
        let err = convert_ndjson_to_pcap(
            io::Cursor::new(bad_input.as_bytes()),
            &mut bad_writer,
            &ClientFilter::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("line 3"), "unexpected error: {err}");
    }

    #[test]
    fn run_to_pcap_does_not_create_output_on_missing_input_or_same_path() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fake-usbd-cli-topcap-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.ndjson");
        let out = dir.join("out.pcap");

        let err = run_to_pcap(&missing, &out, &ClientFilter::default()).unwrap_err();
        assert!(err.to_string().contains("failed to open input"));
        assert!(!out.exists());

        std::fs::write(&out, b"keep-me").unwrap();
        let same_err = run_to_pcap(&out, &out, &ClientFilter::default()).unwrap_err();
        assert!(same_err.to_string().contains("same file"));
        assert_eq!(std::fs::read(&out).unwrap(), b"keep-me");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
