use std::collections::{BTreeMap, BTreeSet};

/// Limits and scheduling priority derived from the active yields.
#[derive(Default)]
pub struct ProjectCaps<'a> {
    by_project: BTreeMap<&'a str, u32>,
    by_limit: BTreeSet<(u32, &'a str)>,
}

impl<'a> ProjectCaps<'a> {
    pub fn new(yields: impl IntoIterator<Item = (&'a str, u32)>) -> Self {
        let mut by_project = BTreeMap::<_, u32>::new();
        for (project, slots) in yields {
            let limit = by_project.entry(project).or_insert(slots);
            *limit = (*limit).min(slots);
        }
        let by_limit = by_project
            .iter()
            .map(|(&project, &slots)| (slots, project))
            .collect();
        Self {
            by_project,
            by_limit,
        }
    }

    pub(super) fn has_priority(&self, project: &str) -> bool {
        self.by_project.contains_key(project)
    }

    pub(super) fn limit_for(&self, project: &str) -> Option<(u32, &str)> {
        // There is one entry per yielding project, so only the first two can matter.
        self.by_limit
            .iter()
            .find(|(_, name)| *name != project)
            .copied()
    }

    pub(super) fn reason(&self, project: &str, total_weight: u64) -> Option<String> {
        let (limit, priority) = self.limit_for(project)?;
        (total_weight > u64::from(limit)).then(|| format!("yield_for_{priority}"))
    }
}
