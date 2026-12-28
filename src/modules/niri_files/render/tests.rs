use std::path::PathBuf;
use std::process::Command;

use midgard_config::Config;
use midgard_theme::{Mode, Theme};

use super::*;

/// The tables of a `config.toml`, read as the daemon reads them.
fn documents(config: &str) -> (Document, Document) {
    let folder = scratch();
    std::fs::write(folder.join("config.toml"), config).unwrap();
    let config = Config::in_dir(&folder);
    let displays = config.load::<Displays>(Displays::TABLE);
    let input = config.load::<Input>(Input::TABLE);
    let layout = config.load::<Layout>(Layout::TABLE);
    let bindings = config.load::<KeyBindings>(KeyBindings::TABLE);
    std::fs::remove_dir_all(&folder).unwrap();
    for error in [
        &displays.error,
        &input.error,
        &layout.error,
        &bindings.error,
    ] {
        assert!(error.is_none(), "{error:?}");
    }
    (
        Document::outputs(&displays.settings),
        Document::main(&input.settings, &layout.settings, &bindings.settings, ""),
    )
}

fn scratch() -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    let folder = std::env::temp_dir().join(format!("vordr-render-{}-{next}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

/// The key of each setting, in order.
fn keys(document: &Document) -> Vec<&str> {
    let pieces = (0..document.len()).filter_map(|index| document.piece(index));
    pieces.map(|piece| piece.key.as_str()).collect()
}

fn all(document: &Document) -> String {
    document.text(&(0..document.len()).collect::<Vec<_>>())
}

/// The text without the comments at the top.
fn body(document: &Document) -> String {
    let text = all(document);
    let text = text.strip_prefix(MARK).expect("it starts with the mark");
    let lines = text.lines().skip_while(|line| line.starts_with("//"));
    lines.map(|line| format!("{line}\n")).collect()
}

/// What the real niri says about `text`, where niri is installed. `validate`
/// only reads the one file it is given.
fn assert_valid(text: &str) {
    let folder = scratch();
    let file = folder.join("test.kdl");
    std::fs::write(&file, text).unwrap();
    let output = Command::new("niri")
        .args(["validate", "-c"])
        .arg(&file)
        .output();
    std::fs::remove_dir_all(&folder).unwrap();
    match output {
        Ok(output) => assert!(
            output.status.success(),
            "{text}\n{}",
            String::from_utf8_lossy(&output.stderr)
        ),
        Err(_) => eprintln!("niri is not installed: not validated"),
    }
}

#[test]
fn nothing_set_gives_only_the_comment() {
    let (outputs, main) = documents("[session]\n");
    for document in [outputs, main] {
        assert_eq!(body(&document), "");
        assert!(all(&document).contains("will be lost"));
        assert_valid(&all(&document));
    }
}

#[test]
fn every_input_setting_is_written_under_its_niri_name() {
    let (_, main) = documents(
        r#"
        [input.keyboard]
        repeat-delay = 300
        repeat-rate = 0
        numlock = false
        xkb = { layout = "us,de", variant = ",nodeadkeys", options = "compose:ralt" }
        [input.touchpad]
        tap = true
        dwt = true
        natural-scroll = true
        accel-speed = 0.25
        accel-profile = "flat"
        scroll-method = "two-finger"
        [input.mouse]
        natural-scroll = true
        accel-speed = -1
        accel-profile = "adaptive"
        scroll-method = "no-scroll"
        "#,
    );
    let expected = r#"
input {
    keyboard {
        repeat-delay 300
        repeat-rate 0
        numlock false
        xkb {
            layout "us,de"
            variant ",nodeadkeys"
            options "compose:ralt"
        }
    }
    touchpad {
        tap
        dwt
        natural-scroll
        accel-speed 0.25
        accel-profile "flat"
        scroll-method "two-finger"
    }
    mouse {
        natural-scroll
        accel-speed -1.0
        accel-profile "adaptive"
        scroll-method "no-scroll"
    }
}
"#;
    assert_eq!(body(&main), expected);
    assert_valid(&all(&main));
}

/// niri refuses `tap false`. Without the block, the user's own `tap` would
/// stay on.
#[test]
fn a_flag_that_is_off_leaves_an_empty_block() {
    let (_, main) = documents("[input]\ntouchpad.tap = false\nmouse.natural-scroll = false\n");
    assert_eq!(
        body(&main),
        "\ninput {\n    touchpad {\n    }\n    mouse {\n    }\n}\n"
    );
    assert_valid(&all(&main));
}

#[test]
fn every_layout_setting_is_written() {
    let (_, main) = documents(
        r#"
        [layout]
        gaps = 12
        center-focused-column = "on-overflow"
        preset-column-widths = [{ proportion = 1 }, { proportion = 0.5 }, { fixed = 1280 }]
        default-column-width = "window"
        "#,
    );
    let expected = r#"
layout {
    gaps 12.0
    center-focused-column "on-overflow"
    preset-column-widths { proportion 1.0; proportion 0.5; fixed 1280; }
    default-column-width { }
}
"#;
    assert_eq!(body(&main), expected);
    assert_valid(&all(&main));

    let (_, main) =
        documents("[layout]\npreset-column-widths = []\ndefault-column-width = { fixed = 800 }\n");
    let expected = "
layout {
    preset-column-widths { }
    default-column-width { fixed 800; }
}
";
    assert_eq!(body(&main), expected);
    assert_valid(&all(&main));
}

/// `1e-7` is a number in KDL too, but niri needs a dot in some places.
#[test]
fn very_small_and_large_numbers_are_written_out() {
    let (_, main) = documents(
        "[layout]\ngaps = 1e-7\npreset-column-widths = [{ proportion = 1e-9 }, { proportion = 1e4 }]\n",
    );
    let text = body(&main);
    assert!(text.contains("gaps 0.0000001\n"), "{text}");
    assert!(
        text.contains("proportion 0.000000001; proportion 10000.0;"),
        "{text}"
    );
    assert_valid(&all(&main));
}

#[test]
fn a_monitor_gets_a_block_only_when_something_is_set() {
    let (outputs, _) = documents(
        r#"
        [displays.eDP-1]
        [displays.DP-1]
        off = false
        [displays."Dell Inc. U2720Q 1234"]
        off = true
        mode = "3840x2160@59.997"
        scale = 1.5
        position = { x = -1707, y = 0 }
        transform = "flipped-90"
        "#,
    );
    let expected = r#"
output "Dell Inc. U2720Q 1234" {
    off
    mode "3840x2160@59.997"
    scale 1.5
    position x=-1707 y=0
    transform "flipped-90"
}
output "DP-1" {
}
"#;
    assert_eq!(body(&outputs), expected);
    assert_valid(&all(&outputs));
}

#[test]
fn key_bindings_are_quoted_because_a_name_can_be_a_number() {
    let (_, main) = documents(
        r#"
        [key-bindings]
        "3" = { action = "quit" }
        "Mod+0x61" = { action = "focus-workspace", args = [3] }
        "Mod+Q" = { action = "close-window" }
        "Mod+T" = { action = "spawn", args = ["alacritty", "--hold"] }
        "#,
    );
    let expected = r#"
binds {
    "3" { quit; }
    "Mod+0x61" { focus-workspace 3; }
    "Mod+Q" { close-window; }
    "Mod+T" { spawn "alacritty" "--hold"; }
}
"#;
    assert_eq!(body(&main), expected);
    assert_valid(&all(&main));
}

/// Texts that try to end their string and add a binding of their own.
const HOSTILE: [&str; 9] = [
    r#"x"; }; } binds { "Mod+Z" { spawn "evil"; } } //"#,
    "x\"\n}\nbinds {\n\"Mod+Z\" { spawn \"evil\"; }\n}\n//",
    r#"x\"; } binds { "Mod+Z" { spawn "evil"; } }"#,
    r"ends with a backslash\",
    r##"r#"raw"# /* comment"##,
    "/* // /- \\u{22}",
    "\r\n\t\u{8}\u{c}\u{1b}\u{7f}",
    "\u{85}\u{2028}\u{2029}\u{feff}\u{202e}",
    "Grüße 日本 🦀",
];

/// Undoes [`quote`] by KDL's rules, or `None` if the text is not one string.
fn unquote(text: &str) -> Option<String> {
    let mut chars = text.strip_prefix('"')?.strip_suffix('"')?.chars();
    let mut plain = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return None,
            '\\' => match chars.next()? {
                c @ ('"' | '\\') => plain.push(c),
                'u' => {
                    let code: String = chars.by_ref().take_while(|c| *c != '}').collect();
                    let code = u32::from_str_radix(code.strip_prefix('{')?, 16).ok()?;
                    plain.push(char::from_u32(code)?);
                }
                _ => return None,
            },
            c if c.is_control() => return None,
            c => plain.push(c),
        }
    }
    Some(plain)
}

#[test]
fn a_quoted_text_is_one_string_with_the_same_content() {
    for text in HOSTILE {
        assert_eq!(unquote(&quote(text)).as_deref(), Some(text));
        assert_eq!(quote(text).lines().count(), 1);
    }
}

/// Each place that takes a text, with each hostile text. The number of lines
/// shows that none of them became a line, and niri that they are still valid.
#[test]
fn a_hostile_text_stays_inside_its_string_everywhere() {
    for text in HOSTILE {
        let q = toml_text(text);
        let (outputs, main) = documents(&format!(
            r#"
            [displays.{q}]
            scale = 2
            [input.keyboard.xkb]
            layout = {q}
            variant = {q}
            options = {q}
            [key-bindings]
            "Mod+A" = {{ action = "spawn", args = [{q}, {q}] }}
            "Mod+B" = {{ action = "spawn-sh", args = [{q}] }}
            "Mod+C" = {{ action = "focus-workspace", args = [{q}] }}
            "Mod+D" = {{ action = "set-workspace-name", args = [{q}] }}
            "Mod+E" = {{ action = "move-workspace-to-monitor", args = [{q}] }}
            "#
        ));
        let k = quote(text);
        assert_eq!(
            body(&outputs),
            format!("\noutput {k} {{\n    scale 2.0\n}}\n")
        );
        let expected = format!(
            r#"
input {{
    keyboard {{
        xkb {{
            layout {k}
            variant {k}
            options {k}
        }}
    }}
}}
binds {{
    "Mod+A" {{ spawn {k} {k}; }}
    "Mod+B" {{ spawn-sh {k}; }}
    "Mod+C" {{ focus-workspace {k}; }}
    "Mod+D" {{ set-workspace-name {k}; }}
    "Mod+E" {{ move-workspace-to-monitor {k}; }}
}}
"#
        );
        assert_eq!(body(&main), expected);
        assert_valid(&all(&outputs));
        assert_valid(&all(&main));
    }
}

/// `text` as a TOML string or key.
fn toml_text(text: &str) -> String {
    let escaped: String = text
        .chars()
        .map(|c| format!("\\U{:08X}", u32::from(c)))
        .collect();
    format!("\"{escaped}\"")
}

#[test]
fn a_hostile_key_name_does_not_get_into_the_file() {
    for text in HOSTILE {
        let key = toml_text(&format!("Mod+{text}"));
        let (_, main) = documents(&format!(
            "[key-bindings]\n{key} = {{ action = \"quit\" }}\n"
        ));
        assert_eq!(body(&main), "", "{text:?}");
    }
}

#[test]
fn a_setting_can_be_left_out_and_its_empty_block_with_it() {
    let (_, main) = documents(
        "[input]\nkeyboard.repeat-rate = 40\nmouse.accel-speed = 1\n[layout]\ngaps = 3\n",
    );
    assert_eq!(
        keys(&main),
        [
            "input.keyboard.repeat-rate",
            "input.mouse.accel-speed",
            "layout.gaps"
        ]
    );
    let text = main.text(&[0, 2]);
    assert!(!text.contains("mouse"), "{text}");
    assert!(text.contains("repeat-rate 40"), "{text}");
    assert!(text.contains("gaps 3.0"), "{text}");
}

#[test]
fn the_keys_for_warnings_are_those_of_the_config_file() {
    let (outputs, main) = documents(
        "[displays.\"A B C\"]\nscale = 1\n[key-bindings]\n\"Mod+Q\" = { action = \"quit\" }\n",
    );
    assert_eq!(keys(&outputs), [r#"displays."A B C".scale"#]);
    assert_eq!(keys(&main), [r#"key-bindings."Mod+Q""#]);
}

/// niri refuses a file with two `layout` blocks, and the theme has one.
#[test]
fn the_look_of_the_theme_and_the_layout_settings_share_one_block() {
    let mut layout = Layout::default();
    layout.gaps = Some(7.0);
    let mut input = Input::default();
    input.keyboard.repeat_rate = Some(40);
    for theme in [Theme::index(Mode::Light), Theme::classic(Mode::Dark)] {
        let look = midgard_theme::export::niri::render(&theme);
        let main = Document::main(&input, &layout, &KeyBindings::default(), &look);
        let text = all(&main);
        assert_eq!(text.matches("layout {").count(), 1, "{text}");
        assert!(text.contains("layout {\n    gaps 7.0\n"), "{text}");
        // All of the look but its comments, which are about the command line
        // tool.
        for line in look.lines().filter(|line| !line.starts_with("//")) {
            assert!(text.contains(line), "{line} is not in {text}");
        }
        assert!(!text.contains("export"), "{text}");
        assert_valid(&text);
        assert_valid(&main.text(&[]));
    }
}
