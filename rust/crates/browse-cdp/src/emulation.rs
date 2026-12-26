//! Emulation overrides that Chrome keeps per target. A cross-site iframe runs as its own target with its own session,
//! so an override sent to the tab alone never reaches it: the tab's user agent, touch, geolocation and offline
//! overrides are sent to every attached child session too, and to each child that attaches later.

use browse_core::Emulation;
use serde_json::{Value, json};

use crate::network::enable_params;

/// A CDP command for a child session.
pub(crate) type Command = (&'static str, Value);

/// The overrides currently in force on the tab that child targets need too.
#[derive(Default, Clone)]
pub(crate) struct ChildEmulation {
    user_agent: Option<Value>,
    geolocation: Option<Value>,
    touch: Option<Value>,
    offline: bool,
}

fn network_conditions(offline: bool) -> Value {
    json!({ "offline": offline, "latency": 0, "downloadThroughput": -1, "uploadThroughput": -1 })
}

impl ChildEmulation {
    /// Whether any override is in force, so new child targets should wait for them before running.
    pub(crate) fn active(&self) -> bool {
        self.user_agent.is_some() || self.geolocation.is_some() || self.touch.is_some() || self.offline
    }

    /// Records `change` and returns the commands that bring an attached child in line with it. `capture` says whether
    /// network capture keeps the Network domain enabled on children, so going online must leave it on.
    pub(crate) fn record(&mut self, change: &Emulation, capture: bool) -> Vec<Command> {
        match change {
            Emulation::Viewport(_) | Emulation::Media(_) => Vec::new(),
            Emulation::UserAgent(agent) => {
                let params = crate::ua::user_agent_override_params(agent.as_deref());
                let set = agent.as_deref().is_some_and(|a| !a.trim().is_empty());
                self.user_agent = set.then(|| params.clone());
                vec![("Emulation.setUserAgentOverride", params)]
            }
            Emulation::Geolocation(None) => {
                self.geolocation = None;
                vec![("Emulation.clearGeolocationOverride", json!({}))]
            }
            Emulation::Geolocation(Some(geo)) => {
                let params = json!({ "latitude": geo.latitude, "longitude": geo.longitude, "accuracy": geo.accuracy });
                self.geolocation = Some(params.clone());
                vec![("Emulation.setGeolocationOverride", params)]
            }
            Emulation::Touch(max_points) => {
                let params = json!({ "enabled": max_points.is_some(), "maxTouchPoints": max_points.unwrap_or(1) });
                self.touch = max_points.is_some().then(|| params.clone());
                vec![("Emulation.setTouchEmulationEnabled", params)]
            }
            Emulation::Offline(true) => {
                self.offline = true;
                vec![("Network.enable", enable_params()), ("Network.emulateNetworkConditions", network_conditions(true))]
            }
            Emulation::Offline(false) => {
                self.offline = false;
                let mut commands = vec![("Network.emulateNetworkConditions", network_conditions(false))];
                if !capture {
                    commands.push(("Network.disable", json!({})));
                }
                commands
            }
        }
    }

    /// The commands that apply every override in force to a child that just attached.
    pub(crate) fn commands(&self) -> Vec<Command> {
        let mut commands = Vec::new();
        if let Some(params) = &self.user_agent {
            commands.push(("Emulation.setUserAgentOverride", params.clone()));
        }
        if let Some(params) = &self.geolocation {
            commands.push(("Emulation.setGeolocationOverride", params.clone()));
        }
        if let Some(params) = &self.touch {
            commands.push(("Emulation.setTouchEmulationEnabled", params.clone()));
        }
        if self.offline {
            commands.push(("Network.enable", enable_params()));
            commands.push(("Network.emulateNetworkConditions", network_conditions(true)));
        }
        commands
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn methods(commands: &[Command]) -> Vec<&'static str> {
        commands.iter().map(|(method, _)| *method).collect()
    }

    #[test]
    fn a_new_child_gets_only_the_overrides_in_force() {
        let mut emulation = ChildEmulation::default();
        assert!(!emulation.active());
        emulation.record(&Emulation::UserAgent(Some("TestAgent/1.0".into())), false);
        emulation.record(&Emulation::Touch(Some(5)), false);
        emulation.record(&Emulation::Offline(true), false);
        assert!(emulation.active());
        assert_eq!(
            methods(&emulation.commands()),
            ["Emulation.setUserAgentOverride", "Emulation.setTouchEmulationEnabled", "Network.enable", "Network.emulateNetworkConditions"]
        );
        emulation.record(&Emulation::UserAgent(None), false);
        emulation.record(&Emulation::Touch(None), false);
        emulation.record(&Emulation::Offline(false), false);
        assert!(!emulation.active());
        assert!(emulation.commands().is_empty());
    }

    #[test]
    fn going_online_leaves_the_network_domain_on_while_capture_needs_it() {
        let mut emulation = ChildEmulation::default();
        emulation.record(&Emulation::Offline(true), true);
        assert_eq!(methods(&emulation.record(&Emulation::Offline(false), true)), ["Network.emulateNetworkConditions"]);
        emulation.record(&Emulation::Offline(true), false);
        assert_eq!(
            methods(&emulation.record(&Emulation::Offline(false), false)),
            ["Network.emulateNetworkConditions", "Network.disable"]
        );
    }
}
