//! Shared single-tab `Browser` test double behind the `testing` Cargo feature.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::{Browser, HandoffResult, TabDriver, TabId, TabInfo, TabOptions, TabState};

/// A single-tab `Browser` test double (tab 1) with configurable flags for unit and live-driver tests.
pub struct SingleTabBrowser {
    pub driver: Arc<dyn TabDriver>,
    pub state: Arc<TabState>,
    pub human: bool,
    pub read_only: bool,
    pub connected_locally: bool,
    pub labs: bool,
    pub busy: Arc<Mutex<HashMap<String, bool>>>,
}

impl SingleTabBrowser {
    pub fn new(driver: Arc<dyn TabDriver>) -> Self {
        Self {
            driver,
            state: Arc::new(TabState::default()),
            human: false,
            read_only: false,
            connected_locally: false,
            labs: false,
            busy: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_state(mut self, state: Arc<TabState>) -> Self {
        self.state = state;
        self
    }

    pub fn with_human(mut self, human: bool) -> Self {
        self.human = human;
        self
    }

    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    pub fn with_connected_locally(mut self, connected_locally: bool) -> Self {
        self.connected_locally = connected_locally;
        self
    }

    pub fn with_labs(mut self, labs: bool) -> Self {
        self.labs = labs;
        self
    }

    pub fn with_busy(mut self, busy: Arc<Mutex<HashMap<String, bool>>>) -> Self {
        self.busy = busy;
        self
    }
}

#[async_trait]
impl Browser for SingleTabBrowser {
    async fn open_tab(&self, _url: Option<&str>, _options: &TabOptions) -> anyhow::Result<TabInfo> {
        anyhow::bail!("not in tests")
    }

    async fn tabs(&self) -> anyhow::Result<Vec<TabInfo>> {
        let mut info = TabInfo::simple(1);
        info.options.read_only = self.read_only;
        Ok(vec![info])
    }

    async fn close_tab(&self, _tab: TabId) -> anyhow::Result<()> {
        Ok(())
    }

    async fn tab_driver(&self, _tab: TabId) -> anyhow::Result<Arc<dyn TabDriver>> {
        Ok(self.driver.clone())
    }

    async fn state(&self, _tab: TabId) -> anyhow::Result<Arc<TabState>> {
        Ok(self.state.clone())
    }

    async fn handoff(&self, _tab: TabId, _message: &str) -> anyhow::Result<HandoffResult> {
        anyhow::bail!("not in tests")
    }

    async fn human_input(&self, _tab: TabId) -> bool {
        self.human
    }

    async fn connected_locally(&self, _tab: TabId) -> bool {
        self.connected_locally
    }

    async fn lab_enabled(&self, _tab: TabId, _lab: &str) -> bool {
        self.labs
    }

    async fn read_only(&self, _tab: TabId) -> bool {
        self.read_only
    }

    fn set_busy(&self, _tab: TabId, key: &str, busy: bool) {
        self.busy.lock().unwrap().insert(key.to_string(), busy);
    }
}
