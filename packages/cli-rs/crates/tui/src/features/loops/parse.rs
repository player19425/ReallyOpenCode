//! Parsing `/loop` commands, cadences, durations, and iteration limits.

/// How often a loop fires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cadence {
    /// Every time a turn ends (the default).
    End,
    /// Every `every` completed turns.
    Turns { every: u32 },
    /// One time only.
    Once,
    /// After a wall-clock interval, measured from the end of the previous iteration.
    Time { interval_ms: u64 },
}

impl Cadence {
    pub fn label(&self) -> String {
        match self {
            Self::End => "every turn".to_owned(),
            Self::Turns { every } => format!("every {every} {}", if *every == 1 { "turn" } else { "turns" }),
            Self::Once => "once".to_owned(),
            Self::Time { interval_ms } => format!("every {}", format_duration(*interval_ms)),
        }
    }
}

/// A parsed `/loop` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Parsed {
    Status,
    Pause,
    Resume,
    Stop,
    RunNow,
    Start { cadence: Cadence, prompt: String, max_iterations: Option<u32> },
}

/// Parses the text after `/loop` (or the dialog's input). Bare input opens the status dialog.
pub fn parse(input: &str) -> Result<Parsed, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(Parsed::Status);
    }
    let whole = trimmed.to_ascii_lowercase();
    match whole.as_str() {
        "status" => return Ok(Parsed::Status),
        "pause" => return Ok(Parsed::Pause),
        "resume" => return Ok(Parsed::Resume),
        "stop" | "clear" | "off" | "cancel" => return Ok(Parsed::Stop),
        "run" | "now" => return Ok(Parsed::RunNow),
        _ => {}
    }
    let (max_iterations, body) = extract_max(trimmed)?;
    if body.is_empty() {
        return Err("Prompt is required".into());
    }
    parse_start(&body, max_iterations)
}

fn parse_start(body: &str, max_iterations: Option<u32>) -> Result<Parsed, String> {
    let (first, rest) = split_word(body).ok_or_else(|| "Prompt is required".to_owned())?;
    let lower = first.to_ascii_lowercase();
    let (cadence, prompt) = match lower.as_str() {
        "end" => (Cadence::End, rest.trim()),
        "once" | "finish" | "end-once" => (Cadence::Once, rest.trim()),
        "turns" => {
            let (number, after) = split_word(rest).ok_or_else(|| {
                "Expected a turn count after `turns`, for example `/loop turns 2 <prompt>`".to_owned()
            })?;
            (Cadence::Turns { every: parse_turns(number)? }, after.trim())
        }
        "every" => parse_every(rest)?,
        _ => match parse_duration(first) {
            Ok(interval_ms) => (Cadence::Time { interval_ms }, rest.trim()),
            Err(error)
                if first.starts_with(|ch: char| ch.is_ascii_digit())
                    && first.chars().any(|ch| ch.is_ascii_alphabetic()) =>
            {
                return Err(error);
            }
            Err(_) => (Cadence::End, body),
        },
    };
    if prompt.is_empty() {
        return Err("Prompt is required".into());
    }
    Ok(Parsed::Start { cadence, prompt: prompt.to_owned(), max_iterations })
}

fn parse_every(rest: &str) -> Result<(Cadence, &str), String> {
    let (next, after) = split_word(rest).ok_or_else(|| {
        "Expected a duration or turn count after `every`, for example `/loop every 30s <prompt>`".to_owned()
    })?;
    if let Ok(interval_ms) = parse_duration(next) {
        return Ok((Cadence::Time { interval_ms }, after.trim()));
    }
    let Ok(every) = next.parse::<u32>() else {
        return Err(format!("Invalid cadence: `{next}` is not a duration or turn count"));
    };
    let (word, after) = split_word(after).ok_or_else(|| {
        "Expected `turns` after the turn count, for example `/loop every 2 turns <prompt>`".to_owned()
    })?;
    if !word.eq_ignore_ascii_case("turns") {
        return Err(format!("Invalid cadence: expected `turns` after `{next}`, found `{word}`"));
    }
    if every == 0 {
        return Err("Turn count must be at least 1".into());
    }
    Ok((Cadence::Turns { every }, after.trim()))
}

fn parse_turns(word: &str) -> Result<u32, String> {
    let every = word.parse::<u32>().map_err(|_| format!("Invalid turn count: `{word}`"))?;
    if every == 0 {
        return Err("Turn count must be at least 1".into());
    }
    if every > 1_000_000 {
        return Err("Turn count is too large".into());
    }
    Ok(every)
}

/// Splits the first whitespace-delimited word from the rest.
fn split_word(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    match text.find(char::is_whitespace) {
        Some(end) => Some((&text[..end], &text[end..])),
        None => Some((text, "")),
    }
}

/// Parses `30s`, `5m`, `1h30m` and similar durations into milliseconds.
pub fn parse_duration(text: &str) -> Result<u64, String> {
    let source = text.trim();
    if source.is_empty() {
        return Err("Duration is empty".into());
    }
    if source.len() > 64 {
        return Err(format!("Invalid duration: `{source}`"));
    }
    let mut total = 0_u64;
    let mut number: Option<u64> = None;
    let mut unit_seen = false;
    for ch in source.chars() {
        if let Some(digit) = ch.to_digit(10) {
            number = Some(
                number
                    .unwrap_or(0)
                    .checked_mul(10)
                    .and_then(|value| value.checked_add(u64::from(digit)))
                    .ok_or_else(|| format!("Duration is too large: `{source}`"))?,
            );
            continue;
        }
        let value = number.take().ok_or_else(|| format!("Invalid duration: `{source}` (use s, m, or h)"))?;
        let scale = match ch.to_ascii_lowercase() {
            's' => 1_000_u64,
            'm' => 60_000,
            'h' => 3_600_000,
            _ => return Err(format!("Invalid duration unit `{ch}` in `{source}` (use s, m, or h)")),
        };
        total = total
            .checked_add(value.checked_mul(scale).ok_or_else(|| format!("Duration is too large: `{source}`"))?)
            .ok_or_else(|| format!("Duration is too large: `{source}`"))?;
        unit_seen = true;
    }
    if number.is_some() {
        return Err(format!("Invalid duration: `{source}` (use s, m, or h)"));
    }
    if !unit_seen || total == 0 {
        return Err(format!("Duration must be greater than zero: `{source}`"));
    }
    Ok(total)
}

/// Formats milliseconds as compact hours/minutes/seconds (`1h30m`, `5m`, `30s`).
pub fn format_duration(ms: u64) -> String {
    let seconds = ms / 1_000;
    if seconds == 0 {
        return format!("{ms}ms");
    }
    let hours = seconds / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let seconds = seconds % 60;
    let mut out = String::new();
    if hours > 0 {
        out.push_str(&format!("{hours}h"));
    }
    if minutes > 0 {
        out.push_str(&format!("{minutes}m"));
    }
    if seconds > 0 || out.is_empty() {
        out.push_str(&format!("{seconds}s"));
    }
    let remainder = ms % 1_000;
    if remainder > 0 {
        out.push_str(&format!("{remainder}ms"));
    }
    out
}

/// Accepts `--max N`, `--max=N`, and `max=N` anywhere in the input, returning the limit and the remaining body.
fn extract_max(input: &str) -> Result<(Option<u32>, String), String> {
    let tokens: Vec<&str> = input.split_whitespace().collect();
    let mut remove = vec![false; tokens.len()];
    let mut max: Option<u32> = None;
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        let lower = token.to_ascii_lowercase();
        let value = if lower == "--max" {
            let value = tokens.get(index + 1).ok_or_else(|| "Expected a number after `--max`".to_owned())?;
            if index + 1 < tokens.len() {
                remove[index + 1] = true;
            }
            remove[index] = true;
            index += 1;
            Some(*value)
        } else if let Some(value) = lower.strip_prefix("--max=").or_else(|| lower.strip_prefix("max=")) {
            remove[index] = true;
            Some(value)
        } else {
            None
        };
        if let Some(value) = value {
            if max.is_some() {
                return Err("Iteration limit was given more than once".into());
            }
            let parsed = value
                .parse::<u32>()
                .map_err(|_| format!("Invalid iteration limit `{value}` (expected a positive whole number)"))?;
            if parsed == 0 {
                return Err("Iteration limit must be at least 1".into());
            }
            max = Some(parsed);
        }
        index += 1;
    }
    if !remove.iter().any(|removed| *removed) {
        return Ok((None, input.to_owned()));
    }
    let body = tokens
        .iter()
        .enumerate()
        .filter_map(|(index, token)| (!remove[index]).then_some(*token))
        .collect::<Vec<_>>()
        .join(" ");
    Ok((max, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_and_status_open_the_dialog() {
        assert_eq!(parse("").unwrap(), Parsed::Status);
        assert_eq!(parse("  ").unwrap(), Parsed::Status);
        assert_eq!(parse("status").unwrap(), Parsed::Status);
    }

    #[test]
    fn control_commands_parse_only_as_whole_commands() {
        assert_eq!(parse("pause").unwrap(), Parsed::Pause);
        assert_eq!(parse("resume").unwrap(), Parsed::Resume);
        for word in ["stop", "clear", "off", "cancel"] {
            assert_eq!(parse(word).unwrap(), Parsed::Stop, "{word}");
        }
        for word in ["run", "now"] {
            assert_eq!(parse(word).unwrap(), Parsed::RunNow, "{word}");
        }
        assert_eq!(
            parse("stop the world").unwrap(),
            Parsed::Start { cadence: Cadence::End, prompt: "stop the world".into(), max_iterations: None }
        );
    }

    #[test]
    fn cadences_parse_in_all_documented_forms() {
        let start = |input: &str| match parse(input).unwrap() {
            Parsed::Start { cadence, prompt, max_iterations } => (cadence, prompt, max_iterations),
            other => panic!("{input}: {other:?}"),
        };
        assert_eq!(start("keep going").0, Cadence::End);
        assert_eq!(start("keep going").1, "keep going");
        assert_eq!(start("end keep going").0, Cadence::End);
        assert_eq!(start("end keep going").1, "keep going");
        assert_eq!(start("once finish up").0, Cadence::Once);
        assert_eq!(start("finish finish up").0, Cadence::Once);
        assert_eq!(start("end-once finish up").0, Cadence::Once);
        assert_eq!(start("every 2 turns check").0, Cadence::Turns { every: 2 });
        assert_eq!(start("turns 3 check").0, Cadence::Turns { every: 3 });
        assert_eq!(start("5m ping").0, Cadence::Time { interval_ms: 300_000 });
        assert_eq!(start("every 30s ping").0, Cadence::Time { interval_ms: 30_000 });
        assert_eq!(start("1h30m ping").0, Cadence::Time { interval_ms: 5_400_000 });
    }

    #[test]
    fn max_is_accepted_before_or_after_the_prompt() {
        let cases = [
            ("5m --max 3 ping", Cadence::Time { interval_ms: 300_000 }, Some(3), "ping"),
            ("5m --max=2 ping", Cadence::Time { interval_ms: 300_000 }, Some(2), "ping"),
            ("5m max=4 ping now", Cadence::Time { interval_ms: 300_000 }, Some(4), "ping now"),
            ("check --max 5", Cadence::End, Some(5), "check"),
        ];
        for (input, cadence, max, prompt) in cases {
            assert_eq!(
                parse(input).unwrap(),
                Parsed::Start { cadence, prompt: prompt.into(), max_iterations: max },
                "{input}"
            );
        }
    }

    #[test]
    fn errors_are_specific() {
        for (input, needle) in [
            ("5m", "Prompt is required"),
            ("every", "Expected a duration or turn count"),
            ("every 2", "Expected `turns`"),
            ("every 0 turns x", "at least 1"),
            ("turns nope x", "Invalid turn count"),
            ("5x ping", "5x"),
            ("5m ping --max", "Expected a number"),
            ("5m ping --max 0", "at least 1"),
            ("5m ping --max nope", "Invalid iteration limit"),
            ("5m ping --max 1 max=2", "more than once"),
        ] {
            let error = parse(input).unwrap_err();
            assert!(error.contains(needle), "{input}: {error:?}");
        }
    }

    #[test]
    fn durations_round_trip() {
        assert_eq!(parse_duration("1h30m").unwrap(), 5_400_000);
        assert_eq!(parse_duration("30S").unwrap(), 30_000);
        assert_eq!(parse_duration("5m").unwrap(), 300_000);
        assert_eq!(format_duration(5_400_000), "1h30m");
        assert_eq!(format_duration(300_000), "5m");
        assert_eq!(format_duration(30_000), "30s");
        assert_eq!(format_duration(90_000), "1m30s");
        assert!(parse_duration("0s").is_err());
        assert!(parse_duration("5").is_err());
        assert!(parse_duration("5x").is_err());
    }
}
