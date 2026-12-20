use nivox_shared::{Config, Display, Scaling};

#[test]
fn a_monitor_can_play_without_a_global_wallpaper() {
    let displays = [Display {
        id: "primary".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        dpi: 96,
        primary: true,
    }];
    let mut config = Config::default();
    config.assignments.insert("primary".into(), "video".into());
    assert!(config.has_selection(&displays));
    assert!(!config.has_selection(&[]));
    config.scaling = Scaling::Span;
    assert!(!config.has_selection(&displays));
    config.current = "shared".into();
    assert_eq!(config.assigned("primary"), "shared");
}
