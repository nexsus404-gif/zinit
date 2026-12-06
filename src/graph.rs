use crate::config::{MountConfig, ServiceConfig};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeKind {
    Mount,
    Service,
}

#[derive(Debug, Clone)]
pub struct Node {
    pub name: String,
    pub kind: NodeKind,
    pub after: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct DependencyGraph {
    nodes: BTreeMap<String, Node>,
}

impl DependencyGraph {
    pub fn new() -> Self {
        Self { nodes: BTreeMap::new() }
    }

    pub fn add_mount(&mut self, m: &MountConfig) -> Result<(), String> {
        let name = m.unit_name();
        self.insert(Node {
            name,
            kind: NodeKind::Mount,
            after: m.after.clone(),
        })
    }

    pub fn add_service(&mut self, s: &ServiceConfig) -> Result<(), String> {
        self.insert(Node {
            name: s.name.clone(),
            kind: NodeKind::Service,
            after: s.after.clone(),
        })
    }

    fn insert(&mut self, node: Node) -> Result<(), String> {
        if self.nodes.contains_key(&node.name) {
            return Err(format!("duplicate unit name: {}", node.name));
        }
        self.nodes.insert(node.name.clone(), node);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&Node> {
        self.nodes.get(name)
    }

    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    pub fn service_names(&self) -> Vec<String> {
        self.nodes
            .values()
            .filter(|n| n.kind == NodeKind::Service)
            .map(|n| n.name.clone())
            .collect()
    }

    pub fn mount_unit_names(&self) -> Vec<String> {
        self.nodes
            .values()
            .filter(|n| n.kind == NodeKind::Mount)
            .map(|n| n.name.clone())
            .collect()
    }

    /// Validate missing dependencies and cycles.
    pub fn validate(&self) -> Result<(), String> {
        for node in self.nodes.values() {
            for dep in &node.after {
                if !self.nodes.contains_key(dep) {
                    return Err(format!("unit '{}' depends on unknown unit '{}'", node.name, dep));
                }
            }
        }
        self.detect_cycle()?;
        Ok(())
    }

    fn detect_cycle(&self) -> Result<(), String> {
        // Kahn's algorithm.
        let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
        let mut edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for name in self.nodes.keys() {
            indegree.insert(name.as_str(), 0);
            edges.insert(name.as_str(), Vec::new());
        }
        for node in self.nodes.values() {
            for dep in &node.after {
                // edge dep -> node
                if let Some(v) = edges.get_mut(dep.as_str()) {
                    v.push(node.name.as_str());
                }
                if let Some(d) = indegree.get_mut(node.name.as_str()) {
                    *d += 1;
                }
            }
        }

        let mut q: VecDeque<&str> = indegree
            .iter()
            .filter(|(_, d)| **d == 0)
            .map(|(n, _)| *n)
            .collect();
        let mut visited = 0usize;
        while let Some(n) = q.pop_front() {
            visited += 1;
            if let Some(nexts) = edges.get(n) {
                for m in nexts {
                    if let Some(d) = indegree.get_mut(m) {
                        *d -= 1;
                        if *d == 0 {
                            q.push_back(m);
                        }
                    }
                }
            }
        }
        if visited != self.nodes.len() {
            let mut cycle_nodes: Vec<String> = indegree
                .into_iter()
                .filter(|(_, d)| *d > 0)
                .map(|(n, _)| n.to_string())
                .collect();
            cycle_nodes.sort();
            return Err(format!("dependency cycle detected: {}", cycle_nodes.join(", ")));
        }
        Ok(())
    }

    /// Topological order (dependencies before dependents).
    pub fn topo_order(&self) -> Result<Vec<String>, String> {
        self.validate()?;
        let mut indegree: BTreeMap<String, usize> = BTreeMap::new();
        let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for name in self.nodes.keys() {
            indegree.insert(name.clone(), 0);
            edges.insert(name.clone(), Vec::new());
        }
        for node in self.nodes.values() {
            for dep in &node.after {
                edges.get_mut(dep).unwrap().push(node.name.clone());
                *indegree.get_mut(&node.name).unwrap() += 1;
            }
        }
        // Deterministic: BTreeMap/BTreeSet order.
        let mut ready: BTreeSet<String> = indegree
            .iter()
            .filter(|(_, d)| **d == 0)
            .map(|(n, _)| n.clone())
            .collect();
        let mut out = Vec::with_capacity(self.nodes.len());
        while let Some(name) = ready.iter().next().cloned() {
            ready.remove(&name);
            out.push(name.clone());
            for next in &edges[&name] {
                let d = indegree.get_mut(next).unwrap();
                *d -= 1;
                if *d == 0 {
                    ready.insert(next.clone());
                }
            }
        }
        if out.len() != self.nodes.len() {
            return Err("dependency cycle detected".to_string());
        }
        Ok(out)
    }

    /// Reverse startup order for shutdown.
    pub fn shutdown_order(&self) -> Result<Vec<String>, String> {
        let mut v = self.topo_order()?;
        v.reverse();
        Ok(v)
    }

    pub fn dependencies_of(&self, name: &str) -> Option<&[String]> {
        self.nodes.get(name).map(|n| n.after.as_slice())
    }
}

pub fn build_graph(mounts: &[MountConfig], services: &[ServiceConfig]) -> Result<DependencyGraph, String> {
    let mut g = DependencyGraph::new();
    for m in mounts {
        g.add_mount(m)?;
    }
    for s in services {
        g.add_service(s)?;
    }
    g.validate()?;
    Ok(g)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MountConfig, RestartPolicy, ServiceConfig};
    use std::collections::BTreeMap;

    fn mount(name: &str, after: &[&str]) -> MountConfig {
        MountConfig {
            name: name.to_string(),
            device: format!("/dev/{}", name),
            target: format!("/{}", name),
            fs: "zonex".to_string(),
            options: vec![],
            auto_fsck: true,
            after: after.iter().map(|s| s.to_string()).collect(),
            required: true,
            device_timeout_ms: 2000,
        }
    }

    fn svc(name: &str, after: &[&str]) -> ServiceConfig {
        ServiceConfig {
            name: name.to_string(),
            command: vec!["/bin/true".to_string()],
            restart: RestartPolicy::No,
            after: after.iter().map(|s| s.to_string()).collect(),
            env: BTreeMap::new(),
            cwd: None,
            stop_timeout_ms: 5000,
            stable_ms: 1000,
        }
    }

    #[test]
    fn mount_nodes_are_virtual_units() {
        let g = build_graph(&[mount("data", &[])], &[]).unwrap();
        assert!(g.get("mount-data").is_some());
        assert_eq!(g.get("mount-data").unwrap().kind, NodeKind::Mount);
    }

    #[test]
    fn service_depends_on_mount_node() {
        let g = build_graph(&[mount("data", &[])], &[svc("app", &["mount-data"])]).unwrap();
        let order = g.topo_order().unwrap();
        let pos_mount = order.iter().position(|n| n == "mount-data").unwrap();
        let pos_app = order.iter().position(|n| n == "app").unwrap();
        assert!(pos_mount < pos_app);
    }

    #[test]
    fn detects_cycle() {
        let a = svc("a", &["b"]);
        let b = svc("b", &["a"]);
        let err = build_graph(&[], &[a, b]).unwrap_err();
        assert!(err.contains("cycle"));
    }

    #[test]
    fn detects_missing_dependency() {
        let err = build_graph(&[], &[svc("app", &["mount-data"])]).unwrap_err();
        assert!(err.contains("unknown unit"));
    }

    #[test]
    fn shutdown_order_is_reverse() {
        let g = build_graph(&[mount("data", &[])], &[svc("app", &["mount-data"])]).unwrap();
        let start = g.topo_order().unwrap();
        let stop = g.shutdown_order().unwrap();
        let mut rev = start.clone();
        rev.reverse();
        assert_eq!(stop, rev);
    }
}
