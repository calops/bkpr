use super::{ExternalLinkHandler, PaneBrowser};
use bkpr_mobile_preview::external_link_url;
use std::rc::Rc;

impl PaneBrowser {
    /// Configure the platform handler that opens validated external links from chat.
    /// The callback runs on the Slint event thread and must return promptly.
    pub fn configure_external_links(&self, open: impl Fn(&str) -> anyhow::Result<()> + 'static) {
        self.external_links
            .replace(Some(Rc::new(open) as ExternalLinkHandler));
    }

    pub(super) fn open_external_link(&self, channel: &str, key: &str) {
        if !self.is_channel(channel) || self.view.get_backend_prompt_open() {
            return;
        }
        let Some(url) = external_link_url(key) else {
            return;
        };
        let Some(open) = self.external_links.borrow().clone() else {
            return;
        };
        if let Err(error) = open(&url) {
            eprintln!("Could not open external link: {error:#}");
        }
    }
}
