use adw::prelude::*;
use relm4::prelude::*;

use deskunion_ipc::FrontendEvent;

use super::PageOutput;
use super::log_state::{LogCategory, LogState};

/// A label that gives up its tail before it widens the Logs toolbar: at large
/// text sizes the default factory pushes the window past its minimum width.
fn ellipsizing_factory() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
            let label = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            item.set_child(Some(&label));
        }
    });
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let text = item
            .item()
            .and_downcast::<gtk::StringObject>()
            .map(|text| text.string());
        if let Some(label) = item.child().and_downcast::<gtk::Label>() {
            label.set_label(text.as_deref().unwrap_or_default());
        }
    });
    factory
}

#[derive(Debug)]
pub enum LogsMsg {
    Frontend(Box<FrontendEvent>),
    FilterChanged(Option<LogCategory>),
    Copy,
    Clear,
}

pub struct LogsPage {
    log: LogState,
}

impl LogsPage {
    #[cfg(all(test, target_os = "linux", feature = "ui-tests"))]
    pub fn has_visible_entries(&self) -> bool {
        self.log.has_visible()
    }
}

#[relm4::component(pub)]
impl SimpleComponent for LogsPage {
    type Init = ();
    type Input = LogsMsg;
    type Output = PageOutput;

    view! {
        gtk::Box {
            set_orientation: gtk::Orientation::Vertical,

            gtk::Box {
                add_css_class: "toolbar",
                set_spacing: 6,

                gtk::DropDown {
                    set_hexpand: true,
                    set_halign: gtk::Align::Start,
                    set_model: Some(&gtk::StringList::new(&["All Events", "Connections", "Audio", "Errors"])),
                    set_factory: Some(&ellipsizing_factory()),
                    set_tooltip_text: Some("Filter Events"),
                    update_property: &[gtk::accessible::Property::Label("Filter Events")],
                    connect_selected_notify[sender] => move |dropdown| {
                        let filter = match dropdown.selected() {
                            1 => Some(LogCategory::Connections),
                            2 => Some(LogCategory::Audio),
                            3 => Some(LogCategory::Errors),
                            _ => None,
                        };
                        sender.input(LogsMsg::FilterChanged(filter));
                    },
                },

                gtk::Button {
                    add_css_class: "flat",
                    set_icon_name: "edit-copy-symbolic",
                    set_tooltip_text: Some("Copy Logs"),
                    update_property: &[gtk::accessible::Property::Label("Copy Logs")],
                    #[watch]
                    set_sensitive: model.log.has_visible(),
                    connect_clicked => LogsMsg::Copy,
                },

                gtk::Button {
                    add_css_class: "flat",
                    set_icon_name: "user-trash-symbolic",
                    set_tooltip_text: Some("Clear Logs"),
                    update_property: &[gtk::accessible::Property::Label("Clear Logs")],
                    #[watch]
                    set_sensitive: model.log.has_visible(),
                    connect_clicked => LogsMsg::Clear,
                },
            },

            gtk::Separator {},

            gtk::Overlay {
                set_vexpand: true,

                gtk::ScrolledWindow {
                    set_hscrollbar_policy: gtk::PolicyType::Never,
                    set_child: Some(&list_box),
                },

                add_overlay = &adw::StatusPage {
                    set_icon_name: Some("view-list-symbolic"),
                    set_title: "No Events",
                    #[watch]
                    set_visible: !model.log.has_visible(),
                },
            },
        }
    }

    fn init(
        _: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let list_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(12)
            .margin_end(12)
            .build();
        let model = LogsPage {
            log: LogState::new(list_box.clone()),
        };
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, message: Self::Input, sender: ComponentSender<Self>) {
        match message {
            LogsMsg::Frontend(event) => self.log.log_event(&event),
            LogsMsg::FilterChanged(filter) => self.log.apply_filter(filter),
            LogsMsg::Copy => {
                if let Some(display) = gtk::gdk::Display::default() {
                    display.clipboard().set_text(&self.log.copy_visible());
                    let _ = sender.output(PageOutput::Toast("Copied".to_string()));
                }
            }
            LogsMsg::Clear => self.log.clear(),
        }
    }
}
