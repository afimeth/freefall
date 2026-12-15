#![allow(dead_code, unused_imports)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use freefall_android::adb::{Adb, AdbRunner};
use freefall_android::config::DeviceConfig;
use freefall_android::device::{Device, Shared, Thumb, UiNode, fingerprint, stand_in_binding};

pub const SERIAL: &str = "test-serial:5555";

type RunnerHandler = Box<dyn Fn(&[String], Duration) -> Result<Vec<u8>, String> + Send + Sync>;

pub struct FakeRunner {
    calls: Mutex<Vec<(Vec<String>, Duration)>>,
    handler: RunnerHandler,
}

impl FakeRunner {
    pub fn new<F>(handler: F) -> Arc<Self>
    where
        F: Fn(&[String], Duration) -> Result<Vec<u8>, String> + Send + Sync + 'static,
    {
        Arc::new(FakeRunner {
            calls: Mutex::new(Vec::new()),
            handler: Box::new(handler),
        })
    }

    pub fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    pub fn calls(&self) -> Vec<(Vec<String>, Duration)> {
        self.calls.lock().unwrap().clone()
    }
}

impl AdbRunner for FakeRunner {
    fn run(&self, args: &[String], timeout: Duration) -> Result<Vec<u8>, String> {
        self.calls.lock().unwrap().push((args.to_vec(), timeout));
        (self.handler)(args, timeout)
    }
}

pub fn device_with_runner(runner: Arc<FakeRunner>, serial: &str) -> Arc<Device> {
    freefall_android::input::enable_test_stub();
    let adb = Adb::with_runner(serial, runner);
    #[allow(clippy::needless_update)]
    let cfg = DeviceConfig {
        serial: serial.to_string(),
        screen: "test".into(),
        ..Default::default()
    };
    Arc::new(Device {
        name: "test".into(),
        cfg,
        adb,
        binding: stand_in_binding(serial, "boot-1"),
        shared: Mutex::new(Shared::default()),
        boot_id: "boot-1".into(),
    })
}

pub fn device(runner: Arc<FakeRunner>) -> Arc<Device> {
    device_with_runner(runner, SERIAL)
}

pub fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/uiautomator/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

pub fn fixture_bytes(name: &str) -> Vec<u8> {
    fixture(name).into_bytes()
}

pub fn xml_with_trailer(name: &str) -> Vec<u8> {
    let mut bytes = fixture_bytes(name);
    bytes.extend_from_slice(b"\nUI hierchary dumped to: /dev/tty\n");
    bytes
}

pub fn thumb(value: u8) -> Thumb {
    Thumb {
        w: 4,
        h: 4,
        px: vec![value; 16],
    }
}

pub fn set_screen(dev: &Device, focus: &str, thumb_value: u8) {
    let mut shared = dev.shared();
    shared.focus = Some(focus.to_string());
    shared.last_thumb = Some(thumb(thumb_value));
    shared.size = (1080, 1920);
}

pub fn set_frame_map(dev: &Device, dev_size: (u32, u32), frame_size: (u32, u32)) {
    let mut shared = dev.shared();
    shared.size = dev_size;
    shared.frame_map = Some(freefall_android::device::FrameMap {
        dev: dev_size,
        frame: frame_size,
    });
}

pub fn current_fp(dev: &Device) -> u64 {
    let shared = dev.shared();
    let focus = shared.focus.as_ref().expect("focus set");
    let thumb = shared.last_thumb.as_ref().expect("thumb set");
    fingerprint(focus, thumb)
}

pub fn find_node<'a>(nodes: &'a [UiNode], pred: &dyn Fn(&UiNode) -> bool) -> Option<&'a UiNode> {
    for node in nodes {
        if pred(node) {
            return Some(node);
        }
        if let Some(found) = find_node(&node.children, pred) {
            return Some(found);
        }
    }
    None
}
