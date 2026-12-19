//! Theme preference and pure chart normalization helpers shared across UI shells.

use serde::{Deserialize, Serialize};

/// Visual theme preference for the desktop shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    /// Warm obsidian + ember-orange dark glassmorphism palette (default).
    #[default]
    Dark,
    /// Clean warm alabaster + ember-orange light palette.
    Light,
}

/// Normalizes a sequence of speed samples (`bytes/sec`) into `[0.0, 1.0]` ratios relative to the peak.
pub fn normalize_sparkline_samples(samples: &[u64]) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    let max = samples.iter().copied().max().unwrap_or(0);
    if max == 0 {
        return vec![0.0; samples.len()];
    }
    samples
        .iter()
        .map(|&v| (v as f32 / max as f32).clamp(0.0, 1.0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_mode_defaults_to_dark() {
        assert_eq!(ThemeMode::default(), ThemeMode::Dark);
    }

    #[test]
    fn normalize_sparkline_samples_handles_empty_flat_and_peaks() {
        assert!(normalize_sparkline_samples(&[]).is_empty());
        assert_eq!(normalize_sparkline_samples(&[0, 0, 0]), vec![0.0, 0.0, 0.0]);

        let norm = normalize_sparkline_samples(&[500, 1000, 250]);
        assert!((norm[0] - 0.5).abs() < f32::EPSILON);
        assert!((norm[1] - 1.0).abs() < f32::EPSILON);
        assert!((norm[2] - 0.25).abs() < f32::EPSILON);
    }
}
