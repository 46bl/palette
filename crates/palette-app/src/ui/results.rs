//! The result list: a `gtk::ListView` over `glib::BoxedAnyObject`-wrapped
//! [`ResultItem`]s. Providers hand us plain data; all rendering decisions
//! live here.

use gtk4 as gtk;
use gtk4::{gio, glib, prelude::*};

use palette_core::ResultItem;

use super::nav;

#[derive(Clone)]
pub struct ResultsList {
    pub view: gtk::ListView,
    store: gio::ListStore,
    selection: gtk::SingleSelection,
}

impl ResultsList {
    pub fn new() -> Self {
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let selection = gtk::SingleSelection::builder()
            .model(&store)
            .autoselect(true)
            .build();

        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, obj| {
            let list_item = obj.downcast_ref::<gtk::ListItem>().expect("ListItem");
            list_item.set_child(Some(&build_row()));
        });
        factory.connect_bind(|_, obj| {
            let list_item = obj.downcast_ref::<gtk::ListItem>().expect("ListItem");
            let row = list_item
                .child()
                .and_downcast::<gtk::Box>()
                .expect("row box");
            let boxed = list_item
                .item()
                .and_downcast::<glib::BoxedAnyObject>()
                .expect("BoxedAnyObject");
            let item = boxed.borrow::<ResultItem>();
            bind_row(&row, &item);
        });

        let view = gtk::ListView::builder()
            .model(&selection)
            .factory(&factory)
            .single_click_activate(false)
            .css_classes(["palette-list"])
            .build();

        Self {
            view,
            store,
            selection,
        }
    }

    pub fn set_items(&self, items: &[ResultItem]) {
        let objects: Vec<glib::BoxedAnyObject> = items
            .iter()
            .cloned()
            .map(glib::BoxedAnyObject::new)
            .collect();
        self.store.splice(0, self.store.n_items(), &objects);
        if !objects.is_empty() {
            self.selection.set_selected(0);
        }
    }

    pub fn len(&self) -> usize {
        self.store.n_items() as usize
    }

    pub fn selected_item(&self) -> Option<ResultItem> {
        let pos = self.selection.selected();
        if pos == gtk::INVALID_LIST_POSITION {
            return None;
        }
        let boxed = self
            .store
            .item(pos)
            .and_downcast::<glib::BoxedAnyObject>()?;
        let item = boxed.borrow::<ResultItem>().clone();
        Some(item)
    }

    pub fn move_selection(&self, delta: i32) {
        let current = match self.selection.selected() {
            gtk::INVALID_LIST_POSITION => None,
            pos => Some(pos),
        };
        if let Some(next) = nav::move_selection(self.len(), current, delta) {
            self.selection.set_selected(next);
            self.view.scroll_to(next, gtk::ListScrollFlags::NONE, None);
        }
    }
}

fn build_row() -> gtk::Box {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .build();

    let icon = gtk::Image::builder().pixel_size(28).build();
    icon.set_widget_name("icon");

    let text = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .hexpand(true)
        .valign(gtk::Align::Center)
        .build();
    let title = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .css_classes(["palette-title"])
        .build();
    title.set_widget_name("title");
    let subtitle = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .css_classes(["palette-subtitle"])
        .build();
    subtitle.set_widget_name("subtitle");
    text.append(&title);
    text.append(&subtitle);

    let provider_tag = gtk::Label::builder()
        .halign(gtk::Align::End)
        .valign(gtk::Align::Center)
        .css_classes(["palette-provider-tag"])
        .build();
    provider_tag.set_widget_name("provider");

    row.append(&icon);
    row.append(&text);
    row.append(&provider_tag);
    row
}

fn bind_row(row: &gtk::Box, item: &ResultItem) {
    let mut child = row.first_child();
    while let Some(widget) = child {
        match widget.widget_name().as_str() {
            "icon" => {
                let image = widget.downcast_ref::<gtk::Image>().expect("Image");
                match &item.icon {
                    Some(palette_core::IconHint::Named(name)) => image.set_icon_name(Some(name)),
                    Some(palette_core::IconHint::Path(path)) => image.set_from_file(Some(path)),
                    None => image.set_icon_name(Some("application-x-executable-symbolic")),
                }
            }
            "provider" => {
                let label = widget.downcast_ref::<gtk::Label>().expect("Label");
                label.set_text(&item.provider_id.to_uppercase());
            }
            _ => {
                // The text column. Error rows (the display-only failure
                // notice) get a red-title accent.
                let is_error = item.id == "error" && item.provider_id.is_empty();
                let mut inner = widget.first_child();
                while let Some(text_widget) = inner {
                    if let Some(label) = text_widget.downcast_ref::<gtk::Label>() {
                        match label.widget_name().as_str() {
                            "title" => {
                                label.set_text(&item.title);
                                if is_error {
                                    label.add_css_class("palette-error");
                                } else {
                                    label.remove_css_class("palette-error");
                                }
                            }
                            "subtitle" => {
                                label.set_text(item.subtitle.as_deref().unwrap_or_default());
                                label.set_visible(item.subtitle.is_some());
                            }
                            _ => {}
                        }
                    }
                    inner = text_widget.next_sibling();
                }
            }
        }
        child = widget.next_sibling();
    }
}
