use crate::{
    i18n::tr,
    model::{self, Operation},
};
use windows_reactor::*;

pub fn confirmation(operation: Option<Operation>) -> ContentDialog {
    let (title, text, button) = operation.and_then(model::confirmation).unwrap_or_default();
    destructive(title, text, button).is_open(operation.is_some())
}

pub fn destructive(title: impl AsRef<str>, text: &str, button: &str) -> ContentDialog {
    ContentDialog::new()
        .title(title)
        .content(paragraph(text))
        .primary_button_text(button)
        .close_button_text(tr("Cancel"))
        .default_button(ContentDialogButton::Close)
}

/// WinUI leaves a plain string dialog content on one line without wrapping.
pub fn paragraph(text: &str) -> TextBlock {
    TextBlock::new()
        .text(text)
        .text_wrapping(TextWrapping::Wrap)
}
