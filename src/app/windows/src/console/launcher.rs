//! What the console shows in seamless mode, when the guest's Start menu does
//! not: what the guest can open.
use super::{Console, Message};
use crate::{app::shared, i18n::tr, keys::VK_RETURN, layout::centered};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::rc::Rc;
use thufur_manager::MachineView;
use windows_reactor::*;

#[derive(Default)]
pub struct Launcher {
    applications: Vec<(u32, String, Option<EncodedImage>)>,
    pub search: String,
    /// The state's number for what shows.
    seen: Option<u64>,
}

impl Launcher {
    pub fn follow(&mut self, view: &MachineView) {
        let now = view.state.applications;
        if self.seen.replace(now) == Some(now) {
            return;
        }
        let applications = shared().manager.applications(view.machine.config.id);
        self.applications = (applications.into_iter())
            .map(|app| {
                let icon = app.icon.and_then(|png| STANDARD.decode(png).ok());
                (app.id, app.name, icon.map(EncodedImage::new))
            })
            .collect();
    }

    fn found(&self) -> impl Iterator<Item = &(u32, String, Option<EncodedImage>)> {
        let search = self.search.trim().to_lowercase();
        (self.applications.iter()).filter(move |(_, name, _)| name.to_lowercase().contains(&search))
    }

    pub fn view(&self, context: &ViewContext<Console>) -> View {
        let first = self.found().next().map(|&(id, ..)| id);
        let sender = context.sender();
        let search = Border::new()
            .max_width(480.0)
            .margin(Thickness::new(12.0, 4.0, 12.0, 8.0))
            .on_preview_key_down(RoutedCallback::new(move |info: KeyEventInfo| {
                let first = first.filter(|_| info.key.0 == VK_RETURN);
                first.is_some_and(|id| sender.send(Message::Launch(id)))
            }))
            .content(
                AutoSuggestBox::new()
                    .placeholder_text(tr("Search"))
                    .text(&self.search)
                    .query_icon(Symbol::Find)
                    .on_text_changed(
                        context.callback(|text: Rc<str>| Message::Search(text.to_string())),
                    ),
            );
        let tiles: Vec<_> = (self.found())
            .map(|(id, name, icon)| {
                let mut lines = Vec::new();
                lines.extend(icon.as_ref().map(|icon| {
                    View::from(
                        Image::new()
                            .source_data(icon.clone())
                            .width(40.0)
                            .height(40.0),
                    )
                }));
                lines.push(
                    TextBlock::new()
                        .text(name)
                        .text_alignment(TextAlignment::Center)
                        .text_trimming(TextTrimming::CharacterEllipsis)
                        .into(),
                );
                let tile = Button::new()
                    .style(ButtonStyle::Subtle)
                    .automation_name(name)
                    .horizontal_alignment(HorizontalAlignment::Stretch)
                    .vertical_alignment(VerticalAlignment::Stretch)
                    .on_click(context.message(Message::Launch(*id)))
                    .content(
                        StackPanel::new()
                            .spacing(8.0)
                            .width(88.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .children(lines),
                    )
                    .tooltip(name);
                keyed(id.to_string(), tile)
            })
            .collect();
        let list: View = if self.applications.is_empty() {
            centered(ProgressRing::new().is_active(true))
        } else if tiles.is_empty() {
            centered(TextBlock::new().text(tr("NoResults")))
        } else {
            ScrollViewer::new()
                .content(
                    VariableSizedWrapGrid::new()
                        .orientation(Orientation::Horizontal)
                        .item_width(112.0)
                        .item_height(104.0)
                        .margin(Thickness::new(8.0, 0.0, 8.0, 8.0))
                        .keyed_children(tiles),
                )
                .into()
        };
        Grid::new()
            .rows([GridLength::Auto, GridLength::STAR])
            .keyed_children([
                keyed("search", search),
                keyed("list", Border::new().grid_row(1).content(list)),
            ])
            .into()
    }
}
