mod agent;

pub mod google {
    pub mod rpc {
        include!(concat!(env!("OUT_DIR"), "/google.rpc.rs"));
        include!(concat!(env!("OUT_DIR"), "/google.rpc.serde.rs"));
    }
}

pub mod tty7 {
    pub mod v1 {
        tonic::include_proto!("tty7.v1");
        include!(concat!(env!("OUT_DIR"), "/tty7.v1.serde.rs"));
    }
}

pub use tty7::v1;

pub const API_VERSION: u32 = 1;

impl v1::State {
    pub fn workspace_for_pane(&self, pane_id: &str) -> Option<&v1::Workspace> {
        let tab = self.tabs.iter().find(|tab| {
            tab.layout
                .as_ref()
                .is_some_and(|layout| layout.pane_ids().contains(&pane_id))
        })?;
        let tab_id = tab.id.as_ref()?;
        self.workspaces
            .iter()
            .find(|ws| ws.tab_ids.contains(tab_id))
    }
}

impl v1::PaneLayout {
    pub fn pane_ids(&self) -> Vec<&str> {
        let mut ids = Vec::new();
        self.collect_pane_ids(&mut ids);
        ids
    }

    fn collect_pane_ids<'a>(&'a self, ids: &mut Vec<&'a str>) {
        match self.node.as_ref().unwrap() {
            v1::pane_layout::Node::PaneId(id) => ids.push(id),
            v1::pane_layout::Node::Split(split) => {
                split.a.as_ref().unwrap().collect_pane_ids(ids);
                split.b.as_ref().unwrap().collect_pane_ids(ids);
            }
        }
    }
}
