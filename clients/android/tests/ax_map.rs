mod uitree_helpers;

use freefall_android::ax::{AndroidAx, focus_package, map_bounds, map_roots, role_for};
use freefall_android::device::UiNode;
use freefall_android::uitree::parse_hierarchy;
use freefall_client_core::privacy::{AxNode, TargetBinding};
use uitree_helpers::{find_node, fixture};

fn synth(class: &str) -> UiNode {
    UiNode {
        class: class.into(),
        package: "com.example.controls".into(),
        enabled: true,
        bounds: [0, 0, 100, 100],
        ..Default::default()
    }
}

fn flatten<'a>(nodes: &'a [AxNode], out: &mut Vec<&'a AxNode>) {
    for node in nodes {
        out.push(node);
        flatten(&node.children, out);
    }
}

fn all(nodes: &[AxNode]) -> Vec<&AxNode> {
    let mut v = Vec::new();
    flatten(nodes, &mut v);
    v
}

fn ax_by_id<'a>(nodes: &'a [AxNode], id: &str) -> &'a AxNode {
    all(nodes)
        .into_iter()
        .find(|n| n.id.as_deref() == Some(id))
        .unwrap_or_else(|| panic!("no node with id {id}"))
}

#[test]
fn class_to_role_mapping_covers_the_table() {
    let binding = TargetBinding {
        pid: 1,
        start_time: 2,
    };

    assert_eq!(role_for(&synth("android.widget.EditText"), None), "field");
    assert_eq!(
        role_for(&synth("android.widget.AutoCompleteTextView"), None),
        "field"
    );
    let mut editable = synth("android.view.View");
    editable.editable = true;
    assert_eq!(role_for(&editable, None), "field");

    assert_eq!(role_for(&synth("android.widget.Button"), None), "button");
    assert_eq!(
        role_for(&synth("android.widget.ImageButton"), None),
        "button"
    );
    assert_eq!(role_for(&synth("com.foo.CustomButton"), None), "button");
    assert_eq!(
        role_for(
            &synth("com.google.android.material.floatingactionbutton.FloatingActionButton"),
            None
        ),
        "button"
    );

    assert_eq!(
        role_for(&synth("android.widget.CheckBox"), None),
        "checkbox"
    );
    assert_eq!(role_for(&synth("android.widget.Switch"), None), "checkbox");
    assert_eq!(
        role_for(&synth("android.widget.ToggleButton"), None),
        "checkbox"
    );
    let mut checkable = synth("android.view.View");
    checkable.checkable = true;
    checkable.clickable = true;
    assert_eq!(role_for(&checkable, None), "checkbox");

    // RadioButton is checkable too; radio must win.
    let mut radio = synth("android.widget.RadioButton");
    radio.checkable = true;
    assert_eq!(role_for(&radio, None), "radio");
    let mut compat_radio = synth("androidx.appcompat.widget.AppCompatRadioButton");
    compat_radio.checkable = true;
    assert_eq!(role_for(&compat_radio, None), "radio");

    assert_eq!(role_for(&synth("android.widget.Spinner"), None), "combobox");
    assert_eq!(
        role_for(&synth("androidx.appcompat.widget.AppCompatSpinner"), None),
        "combobox"
    );
    assert_eq!(role_for(&synth("android.widget.SeekBar"), None), "slider");
    assert_eq!(
        role_for(&synth("androidx.appcompat.widget.AppCompatSeekBar"), None),
        "slider"
    );
    assert_eq!(role_for(&synth("android.widget.TabView"), None), "tab");
    assert_eq!(
        role_for(
            &synth("android.widget.LinearLayout"),
            Some("android.widget.TabWidget")
        ),
        "tab"
    );
    assert_eq!(role_for(&synth("android.widget.TableLayout"), None), "group");
    assert_eq!(role_for(&synth("android.widget.TableRow"), None), "group");

    let mut row = synth("android.widget.LinearLayout");
    row.clickable = true;
    assert_eq!(
        role_for(&row, Some("androidx.recyclerview.widget.RecyclerView")),
        "row"
    );
    assert_eq!(role_for(&row, Some("android.widget.ListView")), "row");
    assert_eq!(role_for(&row, Some("android.widget.GridView")), "row");
    assert_eq!(role_for(&row, Some("android.widget.FrameLayout")), "button");

    let mut container = synth("android.widget.FrameLayout");
    container.clickable = true;
    assert_eq!(role_for(&container, None), "button");

    assert_eq!(role_for(&synth("android.widget.TextView"), None), "text");
    let mut image = synth("android.widget.ImageView");
    assert_eq!(role_for(&image, None), "image");
    image.clickable = true;
    assert_eq!(role_for(&image, None), "button");

    assert_eq!(
        role_for(&synth("android.widget.LinearLayout"), None),
        "group"
    );

    let _ = binding;
}

#[test]
fn maps_controls_fixture_to_expected_roles_titles_labels_and_ids() {
    let binding = TargetBinding {
        pid: 7,
        start_time: 9,
    };
    let roots = parse_hierarchy(&fixture("controls.xml")).unwrap();
    let mapped = map_roots(
        &roots,
        binding,
        "com.example.controls/MainActivity",
        [0.0, 0.0, 1080.0, 1920.0],
        [1080, 1920],
    );
    let nodes = all(&mapped);
    assert!(nodes.iter().all(|n| n.owner == Some(binding)));

    let ok = ax_by_id(&mapped, "ok");
    assert_eq!(ok.role, "button");
    assert_eq!(ok.title.as_deref(), Some("OK"));
    assert!(ok.enabled);

    let back = ax_by_id(&mapped, "back");
    assert_eq!(back.role, "button");
    assert_eq!(back.label.as_deref(), Some("Back"));
    assert_eq!(back.title, None);

    assert_eq!(ax_by_id(&mapped, "toggle").role, "checkbox");
    assert_eq!(ax_by_id(&mapped, "check").role, "checkbox");
    assert_eq!(ax_by_id(&mapped, "radio").role, "radio");
    assert_eq!(ax_by_id(&mapped, "spinner").role, "combobox");
    assert_eq!(ax_by_id(&mapped, "seek").role, "slider");
    assert_eq!(ax_by_id(&mapped, "seek").label.as_deref(), Some("Volume"));
    assert_eq!(ax_by_id(&mapped, "tab_general").role, "tab");
    assert_eq!(
        ax_by_id(&mapped, "tab_general").title.as_deref(),
        Some("General")
    );
    assert_eq!(ax_by_id(&mapped, "tab_advanced").role, "tab");
    assert_eq!(ax_by_id(&mapped, "plain").role, "text");
    assert_eq!(
        ax_by_id(&mapped, "plain").title.as_deref(),
        Some("Plain text")
    );
    assert_eq!(ax_by_id(&mapped, "plain").label.as_deref(), Some("A label"));
    assert_eq!(ax_by_id(&mapped, "logo").role, "image");
    assert_eq!(ax_by_id(&mapped, "open_image").role, "button");

    let card = nodes
        .iter()
        .find(|n| n.label.as_deref() == Some("Card"))
        .unwrap();
    assert_eq!(card.role, "button");
    assert_eq!(card.title.as_deref(), Some("First · Second"));

    let row = nodes.iter().find(|n| n.role == "row").unwrap();
    assert_eq!(row.title.as_deref(), Some("Row title · Row detail"));

    let city = ax_by_id(&mapped, "city");
    assert_eq!(city.role, "field");
    assert_eq!(city.value.as_deref(), Some("Berlin"));
    assert_eq!(city.placeholder.as_deref(), Some("City"));

    assert_eq!(ax_by_id(&mapped, "view_check").role, "checkbox");

    let group = nodes
        .iter()
        .find(|n| n.label.as_deref() == Some("Group"))
        .unwrap();
    assert_eq!(group.role, "group");
    assert_eq!(group.children.len(), 1);

    // SystemUI stays, another package is dropped.
    assert!(ax_by_id(&mapped, "nav_bar").id.is_some());
    assert!(nodes.iter().all(|n| n.title.as_deref() != Some("Drop me")));
}

#[test]
fn maps_settings_fixture_with_field_hint_id_and_disabled_state() {
    let binding = TargetBinding {
        pid: 3,
        start_time: 4,
    };
    let roots = parse_hierarchy(&fixture("settings.xml")).unwrap();
    let mapped = map_roots(
        &roots,
        binding,
        "com.example.settings/SettingsActivity",
        [0.0, 0.0, 1080.0, 1920.0],
        [1080, 1920],
    );
    let field = ax_by_id(&mapped, "search_field");
    assert_eq!(field.role, "field");
    assert_eq!(field.value.as_deref(), Some("hello"));
    assert_eq!(field.placeholder.as_deref(), Some("Search settings"));

    let done = ax_by_id(&mapped, "done");
    assert_eq!(done.role, "button");
    assert!(!done.enabled);

    let switch = ax_by_id(&mapped, "wifi_switch");
    assert_eq!(switch.role, "checkbox");
    assert_eq!(switch.label.as_deref(), Some("Wi-Fi switch"));
    // Hint only belongs on fields.
    assert_eq!(switch.placeholder, None);

    // Other package and its subtree are dropped; SystemUI remains.
    let nodes = all(&mapped);
    assert!(
        nodes
            .iter()
            .all(|n| n.title.as_deref() != Some("Other app"))
    );
    assert!(ax_by_id(&mapped, "clock").title.as_deref() == Some("12:00"));
}

#[test]
fn password_nodes_are_secure_hide_text_children_and_other_packages() {
    let binding = TargetBinding {
        pid: 5,
        start_time: 6,
    };
    let roots = parse_hierarchy(&fixture("password.xml")).unwrap();
    let mapped = map_roots(
        &roots,
        binding,
        "com.example.login/LoginActivity",
        [0.0, 0.0, 1080.0, 1920.0],
        [1080, 1920],
    );
    let nodes = all(&mapped);
    let pw = ax_by_id(&mapped, "password");
    assert_eq!(pw.role, "field");
    assert!(pw.secure);
    assert_eq!(pw.value, None);
    assert_eq!(pw.title, None);
    assert_eq!(pw.label.as_deref(), Some("Password"));
    assert_eq!(pw.placeholder.as_deref(), Some("Password"));
    assert!(pw.children.is_empty());
    assert!(nodes.iter().all(|n| n.title.as_deref() != Some("hunter2")));
    assert!(
        nodes
            .iter()
            .all(|n| n.title.as_deref() != Some("hidden child"))
    );

    let email = ax_by_id(&mapped, "email");
    assert_eq!(email.role, "field");
    assert!(!email.secure);
    assert_eq!(email.value.as_deref(), Some("user@example.com"));

    // IME keyboard package is not front and not systemui: dropped.
    assert!(nodes.iter().all(|n| n.id.as_deref() != Some("keyboard")));
}

#[test]
fn clickable_container_title_skips_password_subtree_and_other_packages() {
    let binding = TargetBinding {
        pid: 11,
        start_time: 12,
    };
    let roots = parse_hierarchy(&fixture("password_container.xml")).unwrap();
    let mapped = map_roots(
        &roots,
        binding,
        "com.example.login/LoginActivity",
        [0.0, 0.0, 1080.0, 1920.0],
        [1080, 1920],
    );
    let card = ax_by_id(&mapped, "card");
    assert_eq!(card.role, "button");
    assert_eq!(card.title, None);

    let other_card = ax_by_id(&mapped, "other_card");
    assert_eq!(other_card.role, "button");
    assert_eq!(other_card.title, None);

    let pw = ax_by_id(&mapped, "password");
    assert!(pw.secure);
    assert!(pw.children.is_empty());
    assert!(
        all(&mapped).iter().all(|n| {
            n.title
                .as_deref()
                .is_none_or(|t| !t.contains("hunter2")
                    && !t.contains("hidden child")
                    && !t.contains("Other app secret")
                    && !t.contains("Other app title"))
        })
    );
}

#[test]
fn device_pixels_are_converted_to_frame_pixels() {
    assert_eq!(
        map_bounds(
            [100, 200, 300, 400],
            [0.0, 0.0, 2560.0, 1600.0],
            [1280, 800]
        ),
        [50, 100, 100, 100]
    );
    assert_eq!(
        map_bounds([100, 200, 300, 400], [10.0, 20.0, 100.0, 50.0], [200, 100]),
        [180, 360, 400, 400]
    );
    // Full-frame mapping is identity.
    assert_eq!(
        map_bounds(
            [40, 140, 1040, 240],
            [0.0, 0.0, 1080.0, 1920.0],
            [1080, 1920]
        ),
        [40, 140, 1000, 100]
    );

    let binding = TargetBinding {
        pid: 1,
        start_time: 1,
    };
    let roots = parse_hierarchy(&fixture("settings.xml")).unwrap();
    let mapped = map_roots(
        &roots,
        binding,
        "com.example.settings/SettingsActivity",
        [0.0, 0.0, 1080.0, 1920.0],
        [540, 960],
    );
    let field = ax_by_id(&mapped, "search_field");
    assert_eq!(field.rect, [20, 70, 500, 50]);
}

#[test]
fn focus_package_splits_package_from_activity() {
    assert_eq!(focus_package("com.example.app/.Main"), "com.example.app");
    assert_eq!(focus_package("com.example.app"), "com.example.app");
    assert_eq!(focus_package(""), "");
}

#[test]
fn android_ax_constructors_keep_the_device() {
    let runner = uitree_helpers::FakeRunner::new(|_, _| Ok(Vec::new()));
    let dev = uitree_helpers::device(runner);
    let ax = AndroidAx::new(dev.clone());
    assert!(std::ptr::eq(ax.device().as_ref(), dev.as_ref()));
    let ax = AndroidAx::with_wait(dev.clone(), std::time::Duration::from_millis(5));
    assert!(std::ptr::eq(ax.device().as_ref(), dev.as_ref()));
    let _ = find_node(&[], &|_| false);
}
