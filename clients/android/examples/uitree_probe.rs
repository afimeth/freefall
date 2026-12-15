//! Live read-only UI-tree probe: dumps the hierarchy on one or more devices and
//! prints timings, node counts and role counts. It never taps, types or opens
//! anything.
//!
//! Usage: cargo run --release --example uitree_probe -- [SERIAL ...]
//! With no arguments it probes the tab and mediabox from the design doc.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use freefall_android::adb::Adb;
use freefall_android::ax::role_for;
use freefall_android::config::DeviceConfig;
use freefall_android::device::{Device, Shared, UiNode, stand_in_binding};
use freefall_android::uitree::dump_tree;

const DEFAULT_SERIALS: [&str; 2] = ["100.68.242.35:5555", "100.118.43.71:5555"];

fn count_nodes(nodes: &[UiNode]) -> usize {
    nodes.iter().map(|n| 1 + count_nodes(&n.children)).sum()
}

fn role_counts(nodes: &[UiNode], out: &mut BTreeMap<&'static str, usize>) {
    for node in nodes {
        *out.entry(role_for(node, None)).or_insert(0) += 1;
        role_counts(&node.children, out);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let serials: Vec<String> = if args.is_empty() {
        DEFAULT_SERIALS.iter().map(|s| (*s).to_string()).collect()
    } else {
        args
    };
    let adb_path = std::env::var("ADB").unwrap_or_else(|_| "/usr/bin/adb".into());
    for serial in serials {
        let adb = Adb::new(Path::new(&adb_path), &serial);
        // The probe only reads the tree; the binding is never sent anywhere.
        let boot_id = "probe".to_string();
        #[allow(clippy::needless_update)]
        let cfg = DeviceConfig {
            serial: serial.clone(),
            screen: "probe".into(),
            ..Default::default()
        };
        let dev = Device {
            name: serial.clone(),
            cfg,
            adb,
            binding: stand_in_binding(&serial, &boot_id),
            shared: Mutex::new(Shared::default()),
            boot_id,
        };
        let started = Instant::now();
        match dump_tree(&dev) {
            Ok(roots) => {
                let elapsed = started.elapsed();
                let mut roles = BTreeMap::new();
                role_counts(&roots, &mut roles);
                println!(
                    "{serial}: dump {:.2}s, {} roots, {} nodes, roles {:?}",
                    elapsed.as_secs_f64(),
                    roots.len(),
                    count_nodes(&roots),
                    roles
                );
            }
            Err(e) => {
                println!(
                    "{serial}: dump failed after {:.2}s: {e}",
                    started.elapsed().as_secs_f64()
                );
            }
        }
    }
}
