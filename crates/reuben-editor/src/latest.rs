//! A short list of strings, most recent first, shared by the stored lists of recently opened
//! instruments and recently reached engines.

/// How many entries a list keeps. Putting one more drops the oldest.
pub const KEEP: usize = 10;

/// The entries, newest first, and what makes two of them the same entry.
pub struct Latest {
    items: Vec<String>,
    same: fn(&str, &str) -> bool,
}

impl Latest {
    /// `stored`, in order, with a repeat of an earlier entry dropped and the rest cut to
    /// [`KEEP`].
    pub fn load(stored: Vec<String>, same: fn(&str, &str) -> bool) -> Self {
        let mut items: Vec<String> = Vec::with_capacity(KEEP);
        for item in stored {
            if !items.iter().any(|kept| same(kept, &item)) && items.len() < KEEP {
                items.push(item);
            }
        }
        Self { items, same }
    }

    /// Most recent first.
    pub fn items(&self) -> &[String] {
        &self.items
    }

    /// Put `item` first, in place of any entry it is the same as.
    pub fn put(&mut self, item: &str) {
        let same = self.same;
        self.items.retain(|kept| !same(kept, item));
        self.items.insert(0, item.to_string());
        self.items.truncate(KEEP);
    }
}
