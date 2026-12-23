use super::*;

#[test]
fn the_theme_defaults_to_the_design_and_a_file_overrides_it() {
    use super::theme::Theme;
    use ratatui::style::Color;
    let dir = std::env::temp_dir().join(format!("amesh-theme-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = |name: &str, text: &str| {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    };
    let design = Theme::default();
    assert_eq!(design.done, Color::Rgb(0x6e, 0xec, 0xb0));
    let theme = Theme::default().with(
        Theme::load(&file(
            "ok.json",
            r##"{"done": "green", "line": "#102030", "dim": "244", "text": "reset"}"##,
        ))
        .unwrap(),
    );
    assert_eq!((theme.done, theme.dim), (Color::Green, Color::Indexed(244)));
    assert_eq!(
        theme.fail, design.fail,
        "a role the file leaves out keeps the default"
    );
    let unknown = Theme::load(&file("unknown.json", r#"{"glow": "red"}"#)).unwrap_err();
    assert!(
        unknown.contains("unknown colour role glow") && unknown.contains("select_bg"),
        "{unknown}"
    );
    let bad = Theme::load(&file("bad.json", r##"{"done": "#12"}"##)).unwrap_err();
    assert!(bad.contains("done: #12 is not a colour"), "{bad}");
    assert!(Theme::load(&dir.join("missing.json")).is_err());
    let cube = design.indexed();
    assert_eq!(
        cube.done,
        Color::Indexed(85),
        "#6eecb0 is 95,215,175 in the cube"
    );
    let plain = Theme::load(&file("plain.json", r#"{"done": 12}"#)).unwrap_err();
    assert!(plain.contains("done: 12 is not a colour string"), "{plain}");
    assert_eq!(
        theme.clone().indexed().done,
        Color::Green,
        "names are left alone"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn text_wraps_between_cjk_characters_and_keeps_every_one() {
    let text = "结论：三条 prompt 同时发，生成过程中 snapshot 保持 work，abcdefghijklmnopqrstuvwxyz0123456789 结束";
    for max in [7, 10, 16, 34] {
        let lines = layout::wrap(text, max);
        assert!(lines.iter().all(|l| width(l) <= max), "{max}: {lines:?}");
        assert!(
            lines.iter().all(|l| !l.contains('…')),
            "nothing is cut: {lines:?}"
        );
        let kept: String = lines.concat().split_whitespace().collect();
        let all: String = text.split_whitespace().collect();
        assert_eq!(kept, all, "{max}: every character is kept");
    }
    assert_eq!(
        layout::wrap("结论：三条 prompt 同时发", 10),
        ["结论：三条", "prompt 同", "时发"],
        "CJK fills the line and breaks between characters"
    );
}
