mod uitree_helpers;

use freefall_android::uitree::{extract_xml, parse_bounds, parse_dump, parse_hierarchy};
use uitree_helpers::{find_node, fixture, xml_with_trailer};

#[test]
fn parses_fixture_tree_and_attributes() {
    let roots = parse_hierarchy(&fixture("settings.xml")).unwrap();
    assert_eq!(roots.len(), 1);
    let root = &roots[0];
    assert_eq!(root.class, "android.widget.FrameLayout");
    assert_eq!(root.bounds, [0, 0, 1080, 1920]);
    assert!(!root.clickable);
    assert!(root.enabled);

    let field = find_node(&roots, &|n| n.res_id.ends_with(":id/search_field")).unwrap();
    assert_eq!(field.text, "hello");
    assert_eq!(field.hint, "Search settings");
    assert!(field.editable);
    assert!(field.clickable);
    assert_eq!(field.bounds, [40, 140, 1040, 240]);

    let switch = find_node(&roots, &|n| n.res_id.ends_with(":id/wifi_switch")).unwrap();
    assert!(switch.checkable);
    assert_eq!(switch.desc, "Wi-Fi switch");
    assert_eq!(switch.class, "android.widget.Switch");

    let done = find_node(&roots, &|n| n.res_id.ends_with(":id/done")).unwrap();
    assert!(!done.enabled);

    let img = find_node(&roots, &|n| n.res_id.ends_with(":id/search")).unwrap();
    assert!(img.clickable);
    assert_eq!(img.desc, "Search");
}

#[test]
fn parses_password_and_editable_attributes() {
    let roots = parse_hierarchy(&fixture("password.xml")).unwrap();
    let pw = find_node(&roots, &|n| n.res_id.ends_with(":id/password")).unwrap();
    assert!(pw.password);
    assert!(pw.editable);
    assert_eq!(pw.text, "hunter2");
    assert_eq!(pw.children.len(), 1);

    let email = find_node(&roots, &|n| n.res_id.ends_with(":id/email")).unwrap();
    assert!(!email.password);
    assert_eq!(email.hint, "Email address");
}

#[test]
fn parses_trailing_dump_status_line() {
    let bytes = xml_with_trailer("settings.xml");
    let roots = parse_dump(&bytes).unwrap();
    assert_eq!(roots.len(), 1);
    let xml = extract_xml(std::str::from_utf8(&bytes).unwrap()).unwrap();
    assert!(xml.starts_with("<?xml"));
    assert!(xml.ends_with("</hierarchy>"));
}

#[test]
fn extract_xml_ignores_text_before_and_after() {
    let raw = "noise\n<hierarchy rotation=\"0\"></hierarchy>\nUI hierchary dumped to: /dev/tty";
    assert_eq!(
        extract_xml(raw),
        Some("<hierarchy rotation=\"0\"></hierarchy>")
    );
    assert_eq!(extract_xml("ERROR: could not get idle state"), None);
}

#[test]
fn parses_bounds_including_negative_values() {
    assert_eq!(parse_bounds("[0,0][1080,1920]"), Some([0, 0, 1080, 1920]));
    assert_eq!(parse_bounds("[-10, 20][30,40]"), Some([-10, 20, 30, 40]));
    assert_eq!(parse_bounds("garbage"), None);
    assert_eq!(parse_bounds("[1,2][3]"), None);
}

#[test]
fn rejects_bad_xml_and_wrong_root() {
    assert!(parse_hierarchy("<hierarchy").is_err());
    assert!(
        parse_hierarchy("<root/>")
            .unwrap_err()
            .contains("hierarchy")
    );
    assert!(parse_dump(b"not xml").is_err());
    assert!(parse_dump(&[0xff, 0xfe]).is_err());
}

#[test]
fn bad_or_missing_bounds_do_not_drop_the_rest_of_the_dump() {
    let roots = parse_hierarchy(
        r#"<hierarchy>
            <node class="android.widget.TextView" bounds="nope" text="odd"/>
            <node class="android.widget.TextView" text="no bounds"/>
            <node class="android.widget.TextView" bounds="[1,2][30,40]" text="good"/>
        </hierarchy>"#,
    )
    .unwrap();
    assert_eq!(roots.len(), 3);
    assert_eq!(roots[0].bounds, [0, 0, 0, 0]);
    assert_eq!(roots[0].text, "odd");
    assert_eq!(roots[1].bounds, [0, 0, 0, 0]);
    assert_eq!(roots[1].text, "no bounds");
    assert_eq!(roots[2].bounds, [1, 2, 30, 40]);
    assert_eq!(roots[2].text, "good");
}
