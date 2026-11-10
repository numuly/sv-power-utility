// TASKS S5 (F10): the binaries are where an unsafe block could hide; the lib crates
// already forbid it, so the entry points must not be the exception.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::redundant_clone,
        clippy::manual_let_else
    )
)]
//! `sv-sim replay` — offline evidence replay (task book §4.3/P4).
//!
//! This binary never touches a production path: it reads the file named on the command line
//! and prints a report. `closed` drives the plant from the recorded actuators (model fit);
//! `open` feeds the recorded sensors to the real governor and compares its decisions.
//!
//! A 5 min `soak.jsonl` cannot reconstruct individual ticks: for those files the output is a
//! window summary, explicitly labelled diagnostic rather than a tick-for-tick match.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("sv-sim: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let Some(command) = args.first() else {
        return usage();
    };
    if command != "replay" {
        return usage();
    }
    if args
        .iter()
        .skip(1)
        .any(|arg| arg == "--help" || arg == "-h")
    {
        print_help();
        return Ok(());
    }
    let mut jsonl: Option<&str> = None;
    let mut mode: Option<&str> = None;
    let mut ambient = 25.0_f64;
    let mut since: Option<&str> = None;
    let mut until: Option<&str> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--jsonl" => {
                i += 1;
                jsonl = args.get(i).map(String::as_str);
            }
            "--mode" => {
                i += 1;
                mode = args.get(i).map(String::as_str);
            }
            "--ambient" => {
                i += 1;
                ambient = args
                    .get(i)
                    .ok_or("--ambient needs a number")?
                    .parse()
                    .map_err(|_| "--ambient must be a number")?;
            }
            "--since" => {
                i += 1;
                since = args.get(i).map(String::as_str);
            }
            "--until" => {
                i += 1;
                until = args.get(i).map(String::as_str);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        i += 1;
    }
    let path = jsonl.ok_or("--jsonl <file> is required")?;
    let mode = mode.ok_or("--mode open|closed is required")?;
    let text = std::fs::read_to_string(path).map_err(|err| format!("cannot read {path}: {err}"))?;

    let first = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .ok_or("the file is empty")?;
    let is_hotfix = first.contains("\"power_watts\"") || first.contains("\"fan\"");
    if is_hotfix {
        replay_hotfix(&text, mode, ambient)
    } else {
        replay_soak(&text, mode, since, until)
    }
}

fn replay_hotfix(text: &str, mode: &str, ambient: f64) -> Result<(), String> {
    let rows = sv_sim::parse_hotfix(text)?;
    println!("replay: hotfix evidence, {} rows", rows.len());
    match mode {
        "closed" => {
            let report = sv_sim::replay::track_hotfix(&rows, ambient);
            println!(
                "closed (plant driven by the recorded actuators, ambient {ambient:.0} C):\n  \
                 skin MAE {:.2} C, worst {:.2} C\n  die  MAE {:.2} C, worst {:.2} C\n  \
                 first skin divergence {}",
                report.skin_mae_c,
                report.skin_max_c,
                report.die_mae_c,
                report.die_max_c,
                report
                    .first_skin_divergence_s
                    .map_or("none".to_owned(), |t| format!("{t:.1} s"))
            );
            println!(
                "verdict: {}",
                if report.skin_mae_c <= 1.5 && report.die_mae_c <= 5.0 {
                    "within the mean budget (directional regression only)"
                } else {
                    "outside the budget: directional regression only, never a tuning source"
                }
            );
        }
        "open" => {
            let report = sv_sim::replay_decisions(&rows);
            println!(
                "open (recorded sensors -> the real governor):\n  \
                 duty exact {}/{} ({:.1}%), within 5 points {}/{}\n  PL exact {}/{}\n  \
                 first duty divergence {}",
                report.duty_exact,
                report.rows,
                report.match_rate() * 100.0,
                report.duty_within_5,
                report.rows,
                report.pl_exact,
                report.rows,
                report
                    .first_divergence_s
                    .map_or("none".to_owned(), |t| format!("{t:.1} s"))
            );
            if report.journal.contains("FATAL") {
                println!("  journal: FATAL present");
            }
            println!(
                "  note: a manual-override session or a different config legitimately diverges; \
                 this compares decisions, it does not certify them"
            );
        }
        other => return Err(format!("unknown --mode {other:?} (open|closed)")),
    }
    Ok(())
}

fn replay_soak(
    text: &str,
    mode: &str,
    since: Option<&str>,
    until: Option<&str>,
) -> Result<(), String> {
    let mut rows = sv_sim::parse_soak(text)?;
    if let Some(since) = since {
        rows.retain(|row| row.at.as_str() >= since);
    }
    if let Some(until) = until {
        rows.retain(|row| row.at.as_str() <= until);
    }
    if rows.is_empty() {
        return Err("no rows left after --since/--until".to_owned());
    }
    let summary = sv_sim::summarise_soak(&rows);
    if mode != "open" && mode != "closed" {
        return Err(format!("unknown --mode {mode:?} (open|closed)"));
    }
    println!(
        "replay: soak window, {} rows (5 min sampling; a tick-for-tick match is NOT possible)\n  \
         unreachable {} row(s), trust_lost {} row(s), journal_errors {} row(s)\n  \
         mode changes {}, claim changes {}",
        summary.rows,
        summary.unreachable_rows,
        summary.trust_lost_rows,
        summary.journal_error_rows,
        summary.mode_changes,
        summary.claim_changes
    );
    if mode == "closed" {
        println!("  closed: not applicable — the sample interval hides the loop's ticks");
    }
    if summary.trust_lost_rows == 0 && summary.journal_error_rows == 0 {
        println!("  verdict: clean window for the audited counters (diagnostic only)");
    } else {
        println!("  verdict: the window contains faults; the first bad row is evidence, not a sim");
    }
    Ok(())
}

fn print_help() {
    println!("{}", HELP);
}

const HELP: &str = "\
usage: sv-sim replay --jsonl <file> --mode open|closed [--ambient C] [--since ISO] [--until ISO]

Replay an execution-evidence file offline. No production path is read or written.

  --jsonl <file>   hotfix-*.jsonl (closed plant fit / open decision replay) or soak.jsonl
  --mode closed    drive the plant from the recorded actuators (model fit; hotfix only)
  --mode open      feed the recorded sensors to the real governor (decision match)
  --ambient C      ambient temperature for the closed plant model (default 25)
  --since ISO      keep soak rows at/after this timestamp
  --until ISO      keep soak rows at/before this timestamp
  --help, -h       print this help

A 5 min soak sample cannot reconstruct per-tick decisions; its output is a counter audit.";

fn usage() -> Result<(), String> {
    Err("usage: sv-sim replay --jsonl <file> --mode open|closed [--ambient C] [--since ISO] [--until ISO] (see --help)"
        .to_owned())
}
