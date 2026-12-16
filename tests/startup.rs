use std::path::PathBuf;

use remex::startup::{
    self, check_exit, counter, instructions_per_request, prefix_bytes, Measurement, Phase, Stats,
    WorkerMeasurement, INSTRUCTIONS_RETIRED, MANY_TURNS, MIB, PEAK_RSS, WARMUP,
};

#[test]
fn stats_summarize_samples_regardless_of_order_and_an_outlier_never_moves_the_median() {
    let cases: &[(&[f64], f64, f64, f64)] = &[
        (&[7.0], 7.0, 7.0, 7.0),
        (&[9.0, 1.0, 5.0], 5.0, 1.0, 9.0),
        (&[1.0, 2.0, 3.0, 10.0], 2.5, 1.0, 10.0),
        (&[10.0, 10.0, 10.0, 10.0, 400.0], 10.0, 10.0, 400.0),
    ];
    for (samples, median, min, max) in cases {
        let stats = Stats::new(samples.iter().copied());
        assert_eq!(stats.len(), samples.len(), "samples {samples:?}");
        assert_eq!(stats.median(), *median, "median of {samples:?}");
        assert_eq!(stats.min(), *min, "min of {samples:?}");
        assert_eq!(stats.max(), *max, "max of {samples:?}");
        assert_eq!(stats.spread(), *max - *min, "spread of {samples:?}");
    }
}

#[test]
fn empty_stats_have_no_median() {
    let stats = Stats::new(std::iter::empty());
    assert!(stats.is_empty());
    assert_eq!(stats.len(), 0);
    assert_eq!(stats.median(), 0.0, "an empty sample set reports 0 rather than panicking");
}

#[test]
fn a_time_counter_is_read_by_its_name_and_a_missing_or_non_numeric_one_is_an_error() {
    let bsd = "        0.07 real         0.01 user         0.00 sys\n\
                            9748480  maximum resident set size\n\
                           10755267  instructions retired\n\
                            8213445  cycles elapsed\n";
    let gnu = "\tCommand being timed: \"remex\"\n\
               \tMaximum resident set size (kbytes): 9520\n\
               \tExit status: 0\n";
    let without_counter = "        0.07 real\n            9748480  maximum resident set size\n";
    let cases: &[(&str, &str, Option<u64>)] = &[
        (bsd, PEAK_RSS, Some(9_748_480)),
        (bsd, INSTRUCTIONS_RETIRED, Some(10_755_267)),
        (without_counter, INSTRUCTIONS_RETIRED, None),
        ("        lots  instructions retired\n", INSTRUCTIONS_RETIRED, None),
        ("        nonnumeric  maximum resident set size", PEAK_RSS, None),
        (gnu, PEAK_RSS, None),
        ("", PEAK_RSS, None),
    ];
    for (stderr, name, expected) in cases {
        let got = counter(stderr, name);
        assert_eq!(got.as_ref().ok(), expected.as_ref(), "{name} in {stderr:?}");
        if let Err(err) = got {
            assert!(err.contains(name), "the error names the counter: {err}");
        }
    }
}

#[test]
fn every_probe_must_exit_zero_and_a_signal_is_never_a_measurement() {
    let cases = [
        (Phase::Floor, Some(0), true),
        (Phase::Ready, Some(0), true),
        (Phase::Floor, Some(1), false),
        (Phase::Ready, Some(1), false),
        (Phase::Ready, Some(2), false),
        (Phase::Floor, None, false),
        (Phase::Ready, None, false),
    ];
    for (phase, code, accepted) in cases {
        let got = check_exit(phase, code, "error: boom");
        assert_eq!(got.is_ok(), accepted, "{phase:?} {code:?}: {got:?}");
        if let Err(err) = got {
            assert!(err.contains(phase.as_str()), "the error names the probe: {err}");
        }
    }
}

fn measurement(
    phase: Phase,
    wall_ms: &[f64],
    rss_bytes: Option<f64>,
    binary_bytes: u64,
) -> Measurement {
    Measurement {
        phase,
        wall_ms: Stats::new(wall_ms.iter().copied()),
        rss_bytes: rss_bytes.map(|b| Stats::new([b])),
        binary_bytes,
    }
}

#[test]
fn the_startup_report_states_the_median_spread_rss_and_binary_size() {
    let measured = measurement(Phase::Ready, &[10.0, 11.0, 12.0], Some(9.0 * MIB), 3 * 1024 * 1024);
    assert_eq!(
        startup::render_text(&measured),
        [
            "phase: ready".to_string(),
            format!(
                "startup: median 11.00 ms (min 10.00, max 12.00, spread 2.00; 3 samples), \
                 after {WARMUP} discarded warmups"
            ),
            "peak RSS median: 9.00 MiB".to_string(),
            "binary: 3.00 MiB".to_string(),
        ]
        .join("\n")
    );
    let without_rss = measurement(Phase::Floor, &[5.0], None, 1024);
    let text = startup::render_text(&without_rss);
    assert!(text.contains("peak RSS median: not measured"), "{text}");
}

#[test]
fn turn_cost_subtracts_the_one_turn_run_so_startup_drops_out() {
    let cases: &[(f64, f64, usize, f64)] = &[
        (5.0, 44.0, 40, 1.0),
        (5.0, 5.0, 40, 0.0),
        (5.0, 7.0, 3, 1.0),
        (5.0, 9.0, 2, 4.0),
        (5.0, 9.0, 1, 4.0),
    ];
    for (one, many, turns, per_request) in cases {
        assert_eq!(
            instructions_per_request(*one, *many, *turns),
            *per_request,
            "{one} {many} {turns}"
        );
    }
}

#[test]
fn every_probe_turn_is_a_single_request_without_tool_calls() {
    let script: serde_json::Value =
        serde_json::from_str(&startup::single_request_turns_script(MANY_TURNS)).unwrap();
    let replies = script["responses"].as_array().expect("a response list");
    assert_eq!(replies.len(), MANY_TURNS, "one scripted reply per turn");
    for reply in replies {
        let kinds: Vec<&str> =
            reply["items"].as_array().unwrap().iter().filter_map(|i| i["type"].as_str()).collect();
        assert_eq!(kinds, ["text_delta", "stop"], "{reply}");
        assert_eq!(reply["items"][1]["reason"], "end_turn", "{reply}");
        let text = reply["items"][0]["text"].as_str().unwrap();
        assert!(remex::agent::outcome::well_formed(text), "{text:?} needs no outcome re-ask");
    }

    let fixture = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fake_responses_server.py"),
    )
    .unwrap();
    assert!(!fixture.contains("function_call"), "the HTTP fixture never asks for a tool");
    let text = fixture
        .lines()
        .find_map(|line| line.trim().strip_prefix("text = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("the HTTP fixture names its reply text")
        .replace("\\n", "\n");
    assert!(remex::agent::outcome::well_formed(&text), "{text:?} needs no outcome re-ask");
}

#[test]
fn the_fixture_provider_needs_no_key_and_answers_under_its_base_url() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let base_url = "http://127.0.0.1:9/v1";
    std::fs::write(&path, startup::fixture_provider_config(base_url)).unwrap();
    let config = remex::agent::Config::load(Some(&path)).expect("a valid user config");
    assert_eq!(config.endpoint.base_url, base_url);
    assert_eq!(config.model(), "m");
    assert_eq!(config.endpoint.resolve_key(), remex::agent::ApiKey::NotNeeded);
}

#[test]
fn prefix_bytes_count_the_instructions_text_and_the_tools_as_sent() {
    let body = br#"{"model":"m","instructions":"be terse\n","tools":[{"type":"function","name":"read"}],"input":[]}"#;
    let tools = r#"[{"type":"function","name":"read"}]"#;
    assert_eq!(prefix_bytes(body), Some("be terse\n".len() + tools.len()));
    let empty = br#"{"instructions":"","tools":[]}"#;
    assert_eq!(prefix_bytes(empty), Some(2));
    assert_eq!(prefix_bytes(br#"{"tools":[]}"#), None, "no instructions");
    assert_eq!(prefix_bytes(br#"{"instructions":"x"}"#), None, "no tools");
    assert_eq!(prefix_bytes(b"not json"), None);
}

fn worker(
    instructions_one: f64,
    instructions_many: f64,
    rss_one_mib: f64,
    rss_many_mib: f64,
    prefix: usize,
) -> WorkerMeasurement {
    WorkerMeasurement {
        instructions_one_turn: Stats::new([instructions_one]),
        instructions_many_turns: Stats::new([instructions_many]),
        rss_bytes_one_turn: Stats::new([rss_one_mib * MIB]),
        rss_bytes_many_turns: Stats::new([rss_many_mib * MIB]),
        prefix_bytes: prefix,
    }
}

#[test]
fn turn_cost_comes_from_the_least_disturbed_runs_so_slowed_samples_cannot_inflate_it() {
    let extra_turns = (MANY_TURNS - 1) as f64;
    let quiet_many = 5.0 + extra_turns;
    let slowed_many = 5.0 + 2.0 * extra_turns;
    let mut m = worker(5.0, quiet_many, 20.0, 21.0, 1000);
    m.instructions_one_turn = Stats::new([5.0, 5.0, 5.0]);
    m.instructions_many_turns = Stats::new([quiet_many, slowed_many, slowed_many]);

    let median_based = instructions_per_request(
        m.instructions_one_turn.median(),
        m.instructions_many_turns.median(),
        MANY_TURNS,
    );
    assert_eq!(median_based, 2.0);
    assert_eq!(m.least_disturbed_instructions_per_request(), 1.0);
}

#[test]
fn the_worker_report_states_turn_cost_rss_and_prefix_bytes() {
    let m = worker(5.0e6, 5.0e6 + (MANY_TURNS - 1) as f64 * 2.5e6, 11.0, 12.0, 9000);
    let text = startup::render_worker_text(&m);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "turn cost: 2.50M instructions per request", "{text}");
    assert_eq!(
        lines[3],
        format!("worker RSS: 11.00 MiB after 1 turn, 12.00 after {MANY_TURNS} turns"),
        "{text}"
    );
    assert_eq!(lines.last(), Some(&"prefix: 9000 bytes"), "{text}");
}

fn release_binary() -> Option<PathBuf> {
    let path = startup::default_binary();
    path.is_file().then_some(path)
}

#[test]
fn the_release_binary_startup_probes_run_clean_and_print_their_measurements() {
    let required = std::env::var("REMEX_STARTUP_BASELINE").is_ok_and(|v| v == "1");
    let Some(bin) = release_binary() else {
        assert!(
            !required,
            "REMEX_STARTUP_BASELINE=1 demands a release binary at {}; run `cargo build --release`",
            startup::default_binary().display()
        );
        eprintln!(
            "SKIP the release startup measurement: no release binary at {} \
             (run `cargo build --release`, or set REMEX_STARTUP_BASELINE=1 to require it)",
            startup::default_binary().display()
        );
        return;
    };

    for phase in [Phase::Floor, Phase::Ready] {
        let m = startup::measure(&bin, phase, startup::SAMPLES, startup::WARMUP)
            .unwrap_or_else(|e| panic!("measuring {} failed: {e}", phase.as_str()));
        assert_eq!(m.wall_ms.len(), startup::SAMPLES);
        assert!(m.wall_ms.median() > 0.0, "a startup cannot take zero time");
        eprintln!("{}", startup::render_text(&m));
    }
}

#[test]
fn the_release_binary_worker_probes_run_clean_and_print_their_measurements() {
    let required = std::env::var("REMEX_STARTUP_BASELINE").is_ok_and(|v| v == "1");
    let Some(bin) = release_binary() else {
        assert!(
            !required,
            "REMEX_STARTUP_BASELINE=1 demands a release binary; run `cargo build --release`"
        );
        eprintln!("SKIP the release worker measurement: no release binary");
        return;
    };
    let Some(m) = startup::measure_worker(&bin)
        .unwrap_or_else(|e| panic!("measuring the worker failed: {e}"))
    else {
        eprintln!("SKIP the release worker measurement: no macOS /usr/bin/time -l");
        return;
    };
    eprintln!("{}", startup::render_worker_text(&m));
}
