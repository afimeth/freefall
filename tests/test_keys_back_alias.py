"""Key aliases used by the Android prompt: press back means press escape."""
from freefall.act.keys import KEY_CODES, normalize_key, parse_combo
from freefall.commands import parse_line
from freefall.safety.gate import SAFE_KEYS


def test_back_aliases_to_escape():
    assert normalize_key("back") == "escape"
    assert normalize_key("BACK") == "escape"
    assert parse_combo("back") == ["escape"]
    assert parse_combo("press back") is None  # parse_combo takes a combo, not a command
    assert "escape" in KEY_CODES
    assert "home" in KEY_CODES


def test_press_back_parses_to_escape_and_is_safe():
    line = parse_line("press back")
    assert line is not None
    assert line.verb == "press"
    assert line.args["keys"] == ["escape"]
    assert set(line.args["keys"]) <= SAFE_KEYS
    assert parse_line("press home").args["keys"] == ["home"]
    assert parse_line("press escape").args["keys"] == ["escape"]
