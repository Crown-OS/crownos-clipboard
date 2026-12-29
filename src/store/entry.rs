//! One captured selection: every mime it was offered as, with its bytes.

use std::{collections::HashSet, sync::Arc};

use crate::{EntrySummary, util::mime, util::text};

pub type EntryId = u64;

/// Mime types in serving preference; text aliases share one allocation.
pub type Payloads = Vec<(String, Arc<[u8]>)>;

const PREVIEW_BYTES: usize = 256;

#[derive(Debug)]
pub struct Entry {
    pub id: EntryId,
    pub mimes: Payloads,
}

impl Entry {
    pub fn payload(&self, mime: &str) -> Option<&Arc<[u8]>> {
        self.mimes
            .iter()
            .find_map(|(offered, payload)| (offered == mime).then_some(payload))
    }

    pub fn preferred(&self) -> Option<(&str, &[u8])> {
        self.mimes
            .first()
            .map(|(mime, payload)| (mime.as_str(), &payload[..]))
    }

    pub fn has_payloads(&self, other: &Payloads) -> bool {
        self.mimes.len() == other.len()
            && self
                .mimes
                .iter()
                .zip(other)
                .all(|((mime, payload), (other_mime, other_payload))| {
                    mime == other_mime && payload == other_payload
                })
    }

    /// Bytes held, counting a payload shared by aliases once.
    pub fn byte_size(&self) -> usize {
        let mut seen = HashSet::new();
        self.mimes
            .iter()
            .enumerate()
            .filter(|(index, (_, payload))| {
                if self.mimes.len() > 8 {
                    return seen.insert(Arc::as_ptr(payload));
                }
                !self.mimes[..*index]
                    .iter()
                    .any(|(_, earlier)| Arc::ptr_eq(earlier, payload))
            })
            .map(|(_, (_, payload))| payload.len())
            .sum()
    }

    pub fn preview(&self) -> &str {
        self.mimes
            .iter()
            .find(|(offered, _)| mime::is_text(offered))
            .map_or("", |(_, payload)| text::utf8_prefix(payload, PREVIEW_BYTES))
    }
}

impl From<&Entry> for EntrySummary {
    fn from(entry: &Entry) -> Self {
        Self {
            id: entry.id,
            mimes: entry.mimes.iter().map(|(mime, _)| mime.clone()).collect(),
            bytes: entry.byte_size() as u64,
            preview: entry.preview().to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_entry(text: &str) -> Entry {
        let shared: Arc<[u8]> = Arc::from(text.as_bytes());
        Entry {
            id: 1,
            mimes: vec![
                ("text/plain;charset=utf-8".into(), Arc::clone(&shared)),
                ("UTF8_STRING".into(), shared),
                ("text/html".into(), Arc::from(&b"<b>x</b>"[..])),
            ],
        }
    }

    #[test]
    fn shared_aliases_count_once() {
        assert_eq!(text_entry("hello").byte_size(), 5 + 8);
    }

    #[test]
    fn summary_counts_allocations_even_when_aliases_are_apart() {
        let mut entry = text_entry("hello");
        entry.mimes.swap(1, 2);
        assert_eq!(EntrySummary::from(&entry).bytes, 13);
        entry.mimes[2].1 = Arc::from(&b"hello"[..]);
        assert_eq!(EntrySummary::from(&entry).bytes, 18);
        for index in 0..16 {
            let alias = Arc::clone(&entry.mimes[index % 3].1);
            entry.mimes.push((format!("alias-{index}"), alias));
        }
        assert_eq!(EntrySummary::from(&entry).bytes, 18);
    }

    #[test]
    fn summary_previews_the_text_payload() {
        let summary = EntrySummary::from(&text_entry("hello"));
        assert_eq!(summary.preview, "hello");
        assert_eq!(summary.mimes.len(), 3);
    }

    #[test]
    fn preferred_is_the_first_mime() {
        let entry = text_entry("hello");
        assert_eq!(
            entry.preferred(),
            Some(("text/plain;charset=utf-8", &b"hello"[..]))
        );
        assert!(entry.payload("image/png").is_none());
    }
}
