//! The Usage tab's numbers: spend and tokens per day, and by agent, model and project, over the
//! last N days. A pure function of the sessions, so it's easy to test.

use crate::data::{day_of, AgentSource, Day, Session};
use std::collections::HashMap;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Group {
    pub label: String,
    pub cost: f64,
    pub tokens: u64,
    pub sessions: usize,
    pub estimated: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub range_days: i64,
    /// oldest first, one entry per day of the range (zeros included)
    pub days: Vec<(i64, Day)>,
    pub today: Day,
    pub week: Day,
    pub total: Day,
    pub sessions: usize,
    pub by_agent: Vec<Group>,
    pub by_model: Vec<Group>,
    pub by_project: Vec<Group>,
}

fn add(d: &mut Day, x: &Day) {
    d.cost += x.cost;
    d.tokens += x.tokens;
    d.estimated |= x.estimated;
    d.est_cost += x.est_cost;
}

fn add_group(groups: &mut HashMap<String, Group>, label: String, sum: Day) {
    let e = groups.entry(label.clone()).or_insert_with(|| Group { label, ..Group::default() });
    e.cost += sum.cost;
    e.tokens += sum.tokens;
    e.sessions += 1;
    e.estimated |= sum.estimated;
}

fn model_label(model: &str) -> String {
    if model.trim().is_empty() { "unknown".into() } else { crate::ui::short_model(model) }
}

pub fn build<'a>(sessions: impl IntoIterator<Item = &'a Session>, project_of: &dyn Fn(&str) -> String, today: i64, range_days: i64) -> Report {
    let first = today - range_days + 1;
    let mut per_day: HashMap<i64, Day> = HashMap::new();
    let mut groups: [HashMap<String, Group>; 3] = Default::default();
    let mut count = 0;
    for s in sessions {
        // this session's days in range, plus its sub-agents' spend on the day each started
        let mut models = HashMap::<String, Day>::new();
        for (&day, value) in s.t.daily.range(first..=today) {
            add(per_day.entry(day).or_default(), value);
            add(models.entry(model_label(s.t.model.as_deref().unwrap_or_default())).or_default(), value);
        }
        for a in &s.agents {
            if a.cost > 0.0 || a.tokens > 0 {
                let Some(at) = a.started.or(a.last_activity) else { continue };
                let day = day_of(at);
                if (first..=today).contains(&day) {
                    let est = matches!(a.source, AgentSource::ClaudeTask | AgentSource::CodexAgent);
                    let estimated = est && a.cost > 0.0;
                    let value = Day { cost: a.cost, tokens: a.tokens, estimated, est_cost: if estimated { a.cost } else { 0.0 } };
                    add(per_day.entry(day).or_default(), &value);
                    add(models.entry(model_label(&a.model)).or_default(), &value);
                }
            }
        }
        if models.is_empty() {
            continue;
        }
        count += 1;
        let mut sum = Day::default();
        // Count the parent session once per participating model, including when
        // several of its sub-agents used the same model.
        for (label, value) in models {
            add(&mut sum, &value);
            add_group(&mut groups[1], label, value);
        }
        add_group(&mut groups[0], s.tool.label().to_string(), sum);
        add_group(&mut groups[2], crate::ui::home_rel(&project_of(&s.t.cwd)), sum);
    }
    let mut r = Report { range_days, sessions: count, ..Report::default() };
    for day in first..=today {
        let d = per_day.get(&day).copied().unwrap_or_default();
        add(&mut r.total, &d);
        if day > today - 7 {
            add(&mut r.week, &d);
        }
        if day == today {
            r.today = d;
        }
        r.days.push((day, d));
    }
    let sorted = |g: &HashMap<String, Group>| {
        let mut v: Vec<Group> = g.values().cloned().collect();
        v.sort_by(|a, b| b.cost.partial_cmp(&a.cost).unwrap_or(std::cmp::Ordering::Equal).then(b.tokens.cmp(&a.tokens)));
        v
    };
    r.by_agent = sorted(&groups[0]);
    r.by_model = sorted(&groups[1]);
    r.by_project = sorted(&groups[2]);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_child_spend_without_double_counting_sessions() {
        let mut s = crate::demo::snapshot().sessions.into_iter().find(|s| !s.agents.is_empty()).unwrap();
        let mut child = s.agents.remove(0);
        let now = crate::data::now_ms();
        let today = day_of(now);
        s.t.model = Some("parent".into());
        s.t.daily.clear();
        s.t.daily.insert(today, Day { cost: 3.0, tokens: 30, ..Day::default() });
        child.started = Some(now);
        child.model = "child".into();
        child.source = AgentSource::ClaudeTask;
        child.cost = 1.0;
        child.tokens = 10;
        s.agents = vec![child.clone(), child];
        let r = build(&[s], &str::to_string, today, 7);
        assert_eq!((r.total.cost, r.total.tokens, r.total.est_cost), (5.0, 50, 2.0));
        assert_eq!((r.sessions, r.by_project[0].cost, r.by_agent[0].tokens), (1, 5.0, 50));
        assert_eq!(r.by_model.len(), 2);
        assert_eq!((r.by_model[0].label.as_str(), r.by_model[0].cost), ("parent", 3.0));
        assert!(!r.by_model[0].estimated);
        let child = &r.by_model[1];
        assert_eq!((child.label.as_str(), child.cost, child.tokens, child.sessions), ("child", 2.0, 20, 1));
        assert!(child.estimated);
    }
}
