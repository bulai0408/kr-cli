pub mod check;
pub mod config;
pub mod decide;
pub mod deliver;
pub mod device;
pub mod doctor;
pub mod hash;
pub mod init;
pub mod lock;
pub mod merge;
pub mod plan;
pub mod pool;
mod prepare;
pub(crate) mod quarantine;
pub mod queue;
pub mod rejudge;
pub mod remote;
pub mod report;
pub mod run;
pub mod setup;
pub mod simulate;
pub mod skill;

use clap::builder::TypedValueParser;
use kr_resource::Resource;

/// clap parser for a resource name.
pub fn resource_parser() -> impl TypedValueParser<Value = Resource> {
    clap::builder::PossibleValuesParser::new(["build", "sim", "light"])
        .map(|s| s.parse::<Resource>().expect("listed above"))
}

/// Short human duration: `45s`, `12m`, `1h05m`.
pub fn human_duration(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// The boot time to plan with: the mean of `boots`. Before a kr that times the wait for
/// a device on its own (#108) has leased anything, the median of `mixed`, the `boot_ms`
/// of older kr versions: a minority of long waits in it does not move the median.
fn typical_boot(
    boots: &[std::time::Duration],
    mixed: &[std::time::Duration],
) -> Option<std::time::Duration> {
    if !boots.is_empty() {
        return Some(boots.iter().sum::<std::time::Duration>() / boots.len() as u32);
    }
    let mut mixed = mixed.to_vec();
    mixed.sort_unstable();
    mixed.get(mixed.len().saturating_sub(1) / 2).copied()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::typical_boot;

    #[test]
    fn boots_mixed_with_waits_only_count_without_others_and_by_their_median() {
        let secs = |v: &[u64]| {
            v.iter()
                .map(|s| Duration::from_secs(*s))
                .collect::<Vec<_>>()
        };
        let mixed = secs(&[600, 2, 900, 3, 2]);
        assert_eq!(typical_boot(&secs(&[4, 6]), &mixed), Some(secs(&[5])[0]));
        assert_eq!(typical_boot(&[], &mixed), Some(secs(&[3])[0]));
        assert_eq!(typical_boot(&[], &[]), None);
    }
}
