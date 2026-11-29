//! Log recipients selected by an operator's app configuration.

use oxidepm_adapter_proto::messages::LogLevel;
use oxidepm_core::{actor::ActorClass, AppSpec};
use oxidepm_db::AppLogSubscriptions;
use serde_json::Value;

use super::handle::{CmdCtx, StartOrigin};

const LEVELS: [(&str, LogLevel); 7] = [
    ("trace", LogLevel::Trace),
    ("debug", LogLevel::Debug),
    ("info", LogLevel::Info),
    ("warn", LogLevel::Warn),
    ("error", LogLevel::Error),
    ("fatal", LogLevel::Fatal),
    ("unknown", LogLevel::Unknown),
];

pub(crate) fn selects(mask: u8, level: LogLevel) -> bool {
    LEVELS
        .iter()
        .enumerate()
        .any(|(index, (_, known))| *known == level && mask & (1 << index) != 0)
}

fn configured_levels(options: &Value) -> Option<u8> {
    let options = options.as_object()?;
    if options.get("log_stream").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let Some(levels) = options.get("log_levels") else {
        return Some((1 << LEVELS.len()) - 1);
    };
    let mut selected = 0;
    for level in levels.as_array()? {
        let label = level.as_str()?;
        let bit = 1 << LEVELS.iter().position(|(name, _)| *name == label)?;
        if selected & bit != 0 {
            return None;
        }
        selected |= bit;
    }
    (selected != 0).then_some(selected)
}

pub(crate) fn configured(spec: &AppSpec) -> AppLogSubscriptions {
    spec.adapters
        .iter()
        .filter_map(|(name, options)| Some((name.clone(), configured_levels(options)?)))
        .collect()
}

pub(super) fn matching(spec: &AppSpec, mut approved: AppLogSubscriptions) -> AppLogSubscriptions {
    approved.retain(|name, levels| {
        spec.adapters.get(name).and_then(configured_levels) == Some(*levels)
    });
    approved
}

pub(super) fn for_start(
    spec: &AppSpec,
    origin: StartOrigin,
    ctx: &CmdCtx,
    current: &AppLogSubscriptions,
) -> AppLogSubscriptions {
    match origin {
        StartOrigin::Resurrect => matching(spec, current.clone()),
        StartOrigin::User
            if ctx.actor.as_deref().is_some_and(|actor| {
                actor
                    .split_once(':')
                    .is_some_and(|(class, _)| class == ActorClass::Human.as_str())
            }) =>
        {
            configured(spec)
        }
        _ => AppLogSubscriptions::new(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_true_with_a_valid_nonempty_filter_selects_live_logs() {
        for options in [
            json!({}),
            json!({"log_stream": false}),
            json!({"log_stream": "true"}),
            json!({"log_stream": true, "log_levels": "warn"}),
            json!({"log_stream": true, "log_levels": [false]}),
            json!({"log_stream": true, "log_levels": ["WARN"]}),
            json!({"log_stream": true, "log_levels": ["warn", "warn"]}),
            json!({"log_stream": true, "log_levels": []}),
        ] {
            assert_eq!(configured_levels(&options), None, "{options}");
        }
        assert_eq!(configured_levels(&json!({"log_stream": true})), Some(127));
        assert_eq!(
            configured_levels(&json!({"log_stream": true, "log_levels": ["warn", "unknown"]})),
            Some(72)
        );
    }
}
