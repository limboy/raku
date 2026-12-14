use raku_protocol::i18n::{AppLanguage, set_language};
use raku_protocol::{tr, tr_cow};

// Keep this test in its own binary. Changing the process-wide locale can race
// with unit tests that format and compare translated messages.
#[test]
fn exported_translation_macros_cover_borrowed_and_interpolated_calls() {
    set_language(AppLanguage::English);
    assert_eq!(tr!("settings.appearance"), "Appearance");
    assert!(matches!(
        tr_cow!("settings.appearance"),
        std::borrow::Cow::Borrowed("Appearance")
    ));
    assert_eq!(tr!("menu.about", app = "Raku"), "About Raku");

    set_language(AppLanguage::SimplifiedChinese);
    assert_eq!(tr!("session.rewound", turn = 3), "已回退到第 3 轮任务之前");

    set_language(AppLanguage::Japanese);
    assert_eq!(
        tr!("session.rewound", turn = 3),
        "タスクをターン 3 の前まで巻き戻しました"
    );
}
