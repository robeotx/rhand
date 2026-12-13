//! Dated list-price cards. Rates are USD per million tokens, never billed money.
use rhand_core::RhandError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub source_url: String,
    pub date: String,
    pub basis: String,
    /// Above this aggregate prompt count, per-request tiers cannot be reconstructed.
    pub max_prompt_tokens: Option<u64>,
}

impl Price {
    pub fn validate(&self, model: &str) -> Result<(), RhandError> {
        let rates = [
            Some(self.input),
            Some(self.output),
            self.cache_read,
            self.cache_write,
        ];
        let date_shape = self.date.len() == 10
            && self.date.bytes().enumerate().all(|(i, c)| match i {
                4 | 7 => c == b'-',
                _ => c.is_ascii_digit(),
            });
        let valid_date = date_shape && {
            let year: u32 = self.date[..4].parse().unwrap_or(0);
            let month: u32 = self.date[5..7].parse().unwrap_or(0);
            let day: u32 = self.date[8..].parse().unwrap_or(0);
            let leap =
                year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
            let days = match month {
                2 if leap => 29,
                2 => 28,
                4 | 6 | 9 | 11 => 30,
                1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
                _ => 0,
            };
            day > 0 && day <= days
        };
        if model.trim().is_empty()
            || rates
                .into_iter()
                .flatten()
                .any(|rate| !rate.is_finite() || rate < 0.0)
            || !(self.source_url.starts_with("https://") || self.source_url.starts_with("http://"))
            || !valid_date
            || self.basis.trim().is_empty()
            || self.max_prompt_tokens == Some(0)
        {
            return Err(RhandError::Config(format!(
                "invalid [prices.{model}]: use finite nonnegative USD/MTok rates, an http(s) source_url, YYYY-MM-DD date, nonempty basis, and a positive max_prompt_tokens if set"
            )));
        }
        Ok(())
    }
}
