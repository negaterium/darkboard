slint::slint! {
    #[edition = "1.19"]
    export component TextInputSpike inherits Window {
        title: "Darkboard Rust text input spike";
        width: 720px;
        height: 220px;
        in-out property <string> value: "";
        forward-focus: input;

        VerticalLayout {
            padding: 24px;
            spacing: 12px;

            Text {
                text: "Unicode / IME boundary probe";
                font-size: 22px;
            }
            input := TextInput {
                text <=> value;
                font-size: 18px;
            }
            Text {
                text: value;
                font-size: 16px;
                wrap: word-wrap;
            }
        }
    }
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = TextInputSpike::new()?;
    ui.show()?;
    ui.run()
}
