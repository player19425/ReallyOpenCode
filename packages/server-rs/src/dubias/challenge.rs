//! Challenge prompts (`shared/challenge-browser.js`), from the embedded `templates.json`.
//! Ported from lmfpd (https://github.com/Ikaleio/dubias), MIT License.

use std::sync::LazyLock;

use rand::RngCore;
use serde::Deserialize;

use crate::dubias::{Challenge, Error};

#[derive(Deserialize)]
struct Language {
    space: String,
    openings: Vec<String>,
    actions: Vec<String>,
    request: String,
    rules: String,
    endings: Vec<String>,
    separators: Vec<String>,
    start: String,
}

#[derive(Deserialize)]
struct Templates {
    languages: Vec<Language>,
}

static TEMPLATES: LazyLock<Vec<Language>> = LazyLock::new(|| {
    serde_json::from_str::<Templates>(include_str!("templates.json"))
        .expect("templates.json is valid")
        .languages
});

/// A uniform index below `length`, with the reference's rejection rule.
fn random_index(length: usize) -> Result<usize, Error> {
    let length = length as u64;
    if length == 0 {
        return Err(Error::new("cannot choose from an empty list"));
    }
    let limit = (1u64 << 32) / length * length;
    let mut rng = rand::thread_rng();
    loop {
        let value = u64::from(rng.next_u32());
        if value < limit {
            return Ok((value % length) as usize);
        }
    }
}

fn choose<T>(values: &[T]) -> Result<&T, Error> {
    Ok(&values[random_index(values.len())?])
}

/// Random challenges in one of the supported languages, each asking for a distinct count from 292 to 332.
pub fn generate_challenges(count: usize) -> Result<Vec<Challenge>, Error> {
    generate_challenges_for(count, None)
}

/// Random challenges. With `size = Some(n)`, every challenge asks for `n` integers (80..=355), which lets
/// the UI test a fixed challenge size such as the 300 integers the task mentions. With `None` the
/// official generator draws distinct counts from 292 to 332, like the reference bank.
pub fn generate_challenges_for(count: usize, size: Option<u32>) -> Result<Vec<Challenge>, Error> {
    if !(1..=3).contains(&count) {
        return Err(Error::new("count must be an integer from 1 to 3."));
    }
    let lengths: Vec<u64> = match size {
        Some(size) if !(80..=355).contains(&size) => {
            return Err(Error::new(
                "challenge size must be an integer from 80 to 355.",
            ));
        }
        Some(size) => vec![u64::from(size); count],
        None => {
            let mut available: Vec<u64> = (292..=332).collect();
            let mut lengths = Vec::with_capacity(count);
            while lengths.len() < count {
                lengths.push(available.remove(random_index(available.len())?));
            }
            lengths
        }
    };
    lengths
        .into_iter()
        .enumerate()
        .map(|(index, length)| {
            let language = choose(&TEMPLATES)?;
            let request = language
                .request
                .replacen("{action}", choose(&language.actions)?, 1)
                .replacen("{count}", &length.to_string(), 1);
            let prompt = [
                choose(&language.openings)?.as_str(),
                &request,
                &language.rules,
                choose(&language.endings)?,
                choose(&language.separators)?,
                &language.start,
            ]
            .join(&language.space);
            Ok(Challenge {
                id: format!("probe-{}-{}", index + 1, uuid::Uuid::new_v4()),
                expected_count: length,
                prompt,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_size_applies_to_every_challenge() {
        let challenges = generate_challenges_for(3, Some(300)).unwrap();
        assert_eq!(challenges.len(), 3);
        for challenge in &challenges {
            assert_eq!(challenge.expected_count, 300);
            assert!(challenge.prompt.contains("300"));
            assert!(!challenge.prompt.contains("{count}"));
            assert!(!challenge.prompt.contains("{action}"));
        }
    }

    #[test]
    fn official_sizes_are_distinct_in_range() {
        let challenges = generate_challenges_for(3, None).unwrap();
        let mut sizes: Vec<u64> = challenges.iter().map(|c| c.expected_count).collect();
        sizes.sort_unstable();
        sizes.dedup();
        assert_eq!(sizes.len(), 3);
        assert!(sizes.iter().all(|size| (292..=332).contains(size)));
    }

    #[test]
    fn rejects_invalid_inputs() {
        assert!(generate_challenges_for(0, None).is_err());
        assert!(generate_challenges_for(4, None).is_err());
        assert!(generate_challenges_for(1, Some(79)).is_err());
        assert!(generate_challenges_for(1, Some(356)).is_err());
    }
}
