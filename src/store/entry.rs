//! One captured selection: every mime it was offered as, with its bytes.

use std::{collections::HashSet, sync::Arc};

use crate::{EntrySummary, util::mime, util::text};

pub type EntryId = u64;

/// Mime types in serving preference; text aliases share one allocation.
pub type Payloads = Vec<(String, Arc<[u8]>)>;

const PREVIEW_BYTES: usize = 256;
const INLINE_DEDUP_LIMIT: usize = 16;

/// Identity key for a live non-empty payload allocation. Callers must only
/// retain this key while at least one strong `Arc<[u8]>` keeps it alive.
pub(crate) fn payload_key(payload: &Arc<[u8]>) -> usize {
    Arc::as_ptr(payload).cast::<u8>().addr()
}

/// Unique payload bytes across `mimes`, counting each shared allocation once
/// even when aliases are not adjacent. Excludes MIME names, container
/// overhead, and allocator/process RSS.
pub(crate) fn payloads_byte_size(mimes: &[(String, Arc<[u8]>)]) -> usize {
    if mimes.len() <= INLINE_DEDUP_LIMIT {
        return mimes
            .iter()
            .enumerate()
            .filter(|(index, (_, payload))| {
                !payload.is_empty()
                    && !mimes[..*index]
                        .iter()
                        .any(|(_, earlier)| Arc::ptr_eq(earlier, payload))
            })
            .map(|(_, (_, payload))| payload.len())
            .fold(0usize, usize::saturating_add);
    }
    let mut seen = HashSet::with_capacity(mimes.len());
    mimes
        .iter()
        .filter(|(_, payload)| !payload.is_empty() && seen.insert(payload_key(payload)))
        .map(|(_, payload)| payload.len())
        .fold(0usize, usize::saturating_add)
}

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

    /// Unique payload bytes held, counting each shared allocation once even
    /// when aliases are not adjacent. Excludes MIME names, container overhead,
    /// and allocator/process RSS.
    pub fn byte_size(&self) -> usize {
        payloads_byte_size(&self.mimes)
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
    fn non_adjacent_shared_aliases_count_once() {
        let shared: Arc<[u8]> = Arc::from(&b"hello"[..]);
        let entry = Entry {
            id: 1,
            mimes: vec![
                ("text/plain;charset=utf-8".into(), Arc::clone(&shared)),
                ("text/html".into(), Arc::from(&b"<b>x</b>"[..])),
                ("UTF8_STRING".into(), shared),
            ],
        };
        assert_eq!(entry.byte_size(), 5 + 8);
    }

    #[test]
    fn large_mime_list_deduplicates_shared_aliases_and_ignores_empty() {
        let shared: Arc<[u8]> = Arc::from(&b"abcdef"[..]);
        let mut mimes = Vec::new();
        for idx in 0..20 {
            mimes.push((format!("x-test/alias-{idx}"), Arc::clone(&shared)));
        }
        mimes.push(("x-test/unique".into(), Arc::from(&b"1234"[..])));
        mimes.push(("x-test/empty".into(), Arc::from(&b""[..])));
        let entry = Entry { id: 1, mimes };
        assert_eq!(entry.byte_size(), 6 + 4);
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
