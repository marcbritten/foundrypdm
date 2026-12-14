//! The configured connectors, found by file type.

use crate::connector::{Connector, extension_of};
use crate::watch::WatchOptions;
use std::path::Path;
use std::time::Duration;

#[derive(Default)]
pub struct Registry {
    connectors: Vec<Box<dyn Connector>>,
}

impl Registry {
    pub fn new(connectors: Vec<Box<dyn Connector>>) -> Registry {
        Registry { connectors }
    }

    pub fn len(&self) -> usize {
        self.connectors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.connectors.is_empty()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Box<dyn Connector>> {
        self.connectors.iter_mut()
    }

    /// The connector with this configuration id.
    pub fn by_id(&mut self, id: &str) -> Option<&mut Box<dyn Connector>> {
        self.connectors.iter_mut().find(|c| c.info().id == id)
    }

    /// The connector that handles `path`'s file type. Configuration checking makes sure no type
    /// has two.
    pub fn for_path(&mut self, path: &Path) -> Option<&mut Box<dyn Connector>> {
        let ext = extension_of(path)?;
        self.connectors.iter_mut().find(|c| c.info().extensions.contains(&ext))
    }

    /// Every connector's design stamp reader and writer.
    pub fn design_stamps(&self) -> Vec<std::sync::Arc<dyn crate::stamp::DesignStamp>> {
        self.connectors.iter().filter_map(|c| c.design_stamp()).collect()
    }

    /// Every connector's sidecar settings, for the export types that have one.
    pub fn sidecars(&self) -> Vec<crate::export::SidecarSpec> {
        self.connectors.iter().filter_map(|c| c.sidecar()).collect()
    }

    /// Every connector's design property reader and writer.
    pub fn design_properties(&self) -> Vec<std::sync::Arc<dyn crate::props::DesignProperties>> {
        self.connectors.iter().filter_map(|c| c.design_properties()).collect()
    }

    /// Every connector's design link reader.
    pub fn design_links(&self) -> Vec<std::sync::Arc<dyn crate::links::DesignLinks>> {
        self.connectors.iter().filter_map(|c| c.design_links()).collect()
    }

    /// Every connector's lock-file convention.
    pub fn lock_conventions(&self) -> Vec<std::sync::Arc<dyn crate::lock::LockConvention>> {
        self.connectors.iter().filter_map(|c| c.lock_convention()).collect()
    }

    /// What the folder watcher needs from all connectors: every file type, every lock-file
    /// convention.
    pub fn watch_options(&self, quiet: Duration) -> WatchOptions {
        let mut extensions: Vec<String> = self.connectors.iter().flat_map(|c| c.info().extensions.clone()).collect();
        extensions.sort();
        extensions.dedup();
        let locks = self.connectors.iter().filter_map(|c| c.lock_convention()).collect();
        let mut sidecar_suffixes: Vec<String> = self
            .connectors
            .iter()
            .filter(|c| c.auto_checkin())
            .filter_map(|c| c.sidecar())
            .map(|spec| spec.suffix.to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        sidecar_suffixes.sort();
        sidecar_suffixes.dedup();
        WatchOptions { extensions, quiet, locks, sidecar_suffixes, ..WatchOptions::new(&[]) }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::AgentConfig;
    use crate::export::ExportConnector;
    use crate::files::FilesConnector;

    #[test]
    fn an_export_connector_is_found_by_its_type_and_its_sidecar_is_listed() {
        let c = AgentConfig::from_toml(
            "[[connector]]\nid = \"cad-export\"\nkind = \"export\"\nextensions = [\"step\", \"stp\"]\n[connector.sidecar]\nsuffix = \".fusion.json\"\nsha256_field = \"step_sha256\"\n",
        )
        .unwrap();
        let mut r = Registry::new(vec![Box::new(ExportConnector::from_config(&c.connectors[0]))]);
        assert_eq!(r.for_path(Path::new("C:/PDM/Desk.STEP")).unwrap().info().id, "cad-export");
        let specs = r.sidecars();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].suffix, ".fusion.json");
        assert_eq!(specs[0].extensions, vec!["step", "stp"]);
    }

    #[test]
    fn finds_by_type_and_id() {
        let c = AgentConfig::from_toml(
            r#"
[[connector]]
id = "drawings"
kind = "files"
extensions = ["pdf", "dxf"]
[[connector]]
id = "plug"
kind = "files"
extensions = ["crv"]
"#,
        )
        .unwrap();
        let mut r = Registry::new(vec![
            Box::new(FilesConnector::from_config(&c.connectors[0])),
            Box::new(FilesConnector::from_config(&c.connectors[1])),
        ]);
        assert_eq!(r.for_path(Path::new("C:/PDM/Sheet.DXF")).unwrap().info().id, "drawings");
        assert_eq!(r.for_path(Path::new("C:/PDM/Job.crv")).unwrap().info().id, "plug");
        assert!(r.for_path(Path::new("C:/PDM/notes.txt")).is_none());
        assert!(r.by_id("plug").is_some());
        let w = r.watch_options(Duration::from_millis(500));
        assert_eq!(w.extensions, vec!["crv", "dxf", "pdf"]);
        assert!(w.locks.is_empty());
    }
}
