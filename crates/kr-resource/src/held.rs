use std::fmt;

use anyhow::Result;

use crate::{Pool, Resource, Slot};

/// The slots around a command, for a kr in it ([`Held`]).
pub const HELD_VAR: &str = "KR_HELD";

/// The slots a command runs under: of the kr that starts it, and of those around that one. In
/// [`HELD_VAR`] as `build:1:<hold ID>,sim:2:<hold ID>`.
///
/// The command has it in its environment for good, also what it leaves in the background. So it
/// counts only as long as the hold it names is there ([`Self::is_in`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Held(Vec<(Resource, u32, u64)>);

impl Held {
    /// Passes over what it cannot read.
    pub fn parse(value: &str) -> Self {
        let slot = |item: &str| {
            let mut parts = item.splitn(3, ':');
            let resource = parts.next()?.parse().ok()?;
            let index = parts.next()?.parse().ok()?;
            Some((resource, index, parts.next()?.parse().ok()?))
        };
        Self(value.split(',').filter_map(slot).collect())
    }

    /// With `slot`, instead of another of its resource. That of a real device is left out: no
    /// command asks for one by name.
    pub fn and(&self, slot: &Slot) -> Self {
        let resource = slot.resource();
        let others = self.0.iter().filter(|held| held.0 != resource);
        let own = (resource, slot.index(), slot.lock().hold_id());
        let own = (resource != Resource::Device).then_some(own);
        Self(others.copied().chain(own).collect())
    }

    /// The slot of `resource`, if there is one.
    pub fn slot(&self, resource: Resource) -> Option<u32> {
        self.0.iter().find(|held| held.0 == resource).map(|h| h.1)
    }

    /// Whether this process still runs under its slot of `resource`: the slot is held, and by
    /// the hold named here. It may have been given back since, and to somebody else.
    pub fn is_in(&self, pool: &Pool, resource: Resource) -> Result<bool> {
        let Some((_, index, id)) = self.0.iter().find(|held| held.0 == resource) else {
            return Ok(false);
        };
        let holder = pool.holder(resource, *index)?;
        Ok(holder.is_some_and(|h| h.hold_id == Some(*id)) && pool.is_held(resource, *index)?)
    }
}

impl fmt::Display for Held {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (n, (resource, index, id)) in self.0.iter().enumerate() {
            let comma = if n == 0 { "" } else { "," };
            write!(f, "{comma}{resource}:{index}:{id}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_reads_what_it_writes_and_passes_over_the_rest() {
        let text = "build:1:77,sim:2:9007199254740991";
        assert_eq!(Held::parse(text).to_string(), text);
        assert_eq!(Held::parse(text).slot(Resource::Sim), Some(2));
        // The second is how kr 0.1.10 and older wrote it.
        for other in ["", "build:1", "x:1:2,build:one:2", "build:1:2:3"] {
            assert_eq!(Held::parse(other), Held::default(), "{other}");
        }
    }
}
