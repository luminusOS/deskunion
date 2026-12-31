#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Connections,
    Audio,
    Logs,
}

impl Page {
    pub const ALL: [Page; 3] = [Page::Connections, Page::Audio, Page::Logs];

    pub fn title(self) -> &'static str {
        match self {
            Page::Connections => "Connections",
            Page::Audio => "Audio",
            Page::Logs => "Logs",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Page::Connections => "video-joined-displays-symbolic",
            Page::Audio => "audio-speakers-symbolic",
            Page::Logs => "view-list-symbolic",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Page::Connections => "connections",
            Page::Audio => "audio",
            Page::Logs => "logs",
        }
    }

    #[cfg(test)]
    pub fn from_name(name: &str) -> Self {
        match name {
            "audio" => Page::Audio,
            "logs" => Page::Logs,
            _ => Page::Connections,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Page;

    #[test]
    fn pages_round_trip_through_their_stack_names() {
        for page in Page::ALL {
            assert_eq!(Page::from_name(page.name()), page);
        }
        assert_eq!(Page::from_name("unknown"), Page::Connections);
    }
}
