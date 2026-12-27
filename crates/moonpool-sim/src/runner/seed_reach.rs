//! [`SeedReach`]: how many seeds reached each assertion site.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// How many seeds ran, and how many of them reached each assertion site.
///
/// One hit proves that a campaign can reach a site. The number of seeds says
/// how far a campaign is from missing it: a site that 2 seeds of 1,000
/// reached is thin, and a site that 900 reached is not.
///
/// A report has the one of its campaign
/// ([`SimulationReport::reach`](crate::SimulationReport::reach)).
/// [`absorb`](Self::absorb) adds up campaigns, and the type is a `serde`
/// value, so a job can write it to a file, add up the files of a night, and
/// keep the sums as history:
///
/// ```rust
/// use moonpool_sim::SeedReach;
///
/// let mut night: SeedReach =
///     serde_json::from_str(r#"{"seeds":100,"sites":{"a retry":7}}"#)?;
/// night.absorb(&serde_json::from_str(
///     r#"{"seeds":50,"sites":{"a retry":1,"a timeout":2}}"#,
/// )?);
/// assert_eq!(night.seeds, 150);
/// assert_eq!(night.of("a retry"), 8);
/// assert_eq!(night.of("a timeout"), 2);
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedReach {
    /// The seeds that ran, the red ones too.
    pub seeds: u64,
    /// For each site that a seed reached, by its full message, the number of
    /// seeds that reached it. A site that no seed reached is not here.
    pub sites: BTreeMap<String, u64>,
}

impl SeedReach {
    /// The number of seeds that reached the site whose full message is
    /// `message`.
    #[must_use]
    pub fn of(&self, message: &str) -> u64 {
        self.sites.get(message).copied().unwrap_or_default()
    }

    /// Add one seed, which reached each of `sites`.
    pub fn add_seed(&mut self, sites: impl IntoIterator<Item = impl Into<String>>) {
        self.seeds += 1;
        // A site that comes twice still counts one seed.
        let sites: std::collections::BTreeSet<String> = sites.into_iter().map(Into::into).collect();
        for site in sites {
            *self.sites.entry(site).or_default() += 1;
        }
    }

    /// Add the seeds of `other`, which are other seeds.
    pub fn absorb(&mut self, other: &Self) {
        self.seeds += other.seeds;
        for (site, seeds) in &other.sites {
            *self.sites.entry(site.clone()).or_default() += seeds;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seed_counts_once_for_each_site() {
        let mut reach = SeedReach::default();
        reach.add_seed(["a", "b", "a"]);
        reach.add_seed(["b"]);
        reach.add_seed([""; 0]);
        assert_eq!((reach.seeds, reach.of("a"), reach.of("b")), (3, 1, 2));
        assert_eq!(reach.of("c"), 0);
    }
}
