//! Canonical Cap'n Proto wire encoding for the cache-key schemas.
//!
//! Cache keys hash these bytes, so the layout is part of the cache format: an
//! offset, an element size or a truncation rule that changes here changes every
//! existing task hash. Fields are written in ordinal order, and the schemas
//! are:
//!
//! - `TaskHashable` (1 data word, 14 pointers): text `globalHash`, text list
//!   `taskDependencyHashes`, text `packageDir`, text `hashOfFiles`, text
//!   `externalDepsHash`, text `task`, `TaskOutputs` `outputs`, text lists
//!   `passThruArgs`, `env`, `resolvedEnvVars`, `passThruEnv`, `EnvMode` at data
//!   bit 0, text list `commandOverride`, `Bool commandOptOut` at data bit 16,
//!   text `experimentalCi`, text list `addedArgs`.
//! - `TaskOutputs` (0 data words, 2 pointers): text lists `inclusions`,
//!   `exclusions`.
//! - `GlobalHashable` (1 data word, 8 pointers): text `globalCacheKey`,
//!   `List(Entry)` `globalFileHashMap`, text `rootExternalDepsHash`, text
//!   `rootInternalDepsHash`, text lists `env`, `resolvedEnvVars`,
//!   `passThroughEnv`, `EnvMode` at data bit 0, `Bool frameworkInference` at
//!   bit 16, `List(Entry)` `engines`, `Bool globalConfiguration` at bit 17.
//! - `FileHashes` (0 data words, 1 pointer): `List(Entry)` `fileHashes`.
//! - `Entry` (0 data words, 2 pointers): text `key`, text `value`.
//! - `Package` in `turborepo-lockfile-hash` (1 data word, 2 pointers): text
//!   `key`, text `version`, `Bool found` at data bit 0.
//!
//! A canonical message is one segment with no segment table. Word 0 holds the
//! root pointer, an object is allocated immediately after everything before it
//! in depth-first field order, and every pointer points forward. A struct keeps
//! only the data words and pointer slots up to its last non-zero field, and a
//! list of structs takes the widest element any member needs.

/// Low two bits of a pointer: `0` is a struct, `1` is a list.
const KIND_LIST: u32 = 1;
const ELEMENT_SIZE_BYTE: u64 = 2;
const ELEMENT_SIZE_POINTER: u64 = 6;
const ELEMENT_SIZE_INLINE_COMPOSITE: u64 = 7;

/// A canonical Cap'n Proto message being built.
pub struct Message {
    bytes: Vec<u8>,
}

impl Message {
    pub fn new() -> Self {
        // Word 0 is the root pointer; the root struct fills it in.
        Self { bytes: vec![0; 8] }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Appends `words` zeroed words and returns the index of the first.
    fn alloc(&mut self, words: usize) -> u32 {
        let at = (self.bytes.len() / 8) as u32;
        self.bytes.resize(self.bytes.len() + words * 8, 0);
        at
    }

    /// Writes one word of a struct's data section.
    pub fn write_word(&mut self, at: u32, word: u64) {
        let start = at as usize * 8;
        self.bytes[start..start + 8].copy_from_slice(&word.to_le_bytes());
    }

    /// Pointer bits shared by both kinds: the offset counts words from the
    /// word after the pointer.
    fn pointer(at: u32, target: u32, kind: u32) -> u64 {
        let offset = (target as i64 - at as i64 - 1) as u32;
        u64::from((offset << 2) | kind)
    }

    /// Points the pointer at `at` to a new struct, and returns the struct's
    /// first word so its fields can be written.
    pub fn init_struct(&mut self, at: u32, data_words: u16, pointer_count: u16) -> u32 {
        let target = self.alloc(data_words as usize + pointer_count as usize);
        let word = Self::pointer(at, target, 0)
            | (u64::from(data_words) << 32)
            | (u64::from(pointer_count) << 48);
        self.write_word(at, word);
        target
    }

    fn set_list(&mut self, at: u32, target: u32, element_size: u64, count: u32) {
        let word =
            Self::pointer(at, target, KIND_LIST) | (((u64::from(count) << 3) | element_size) << 32);
        self.write_word(at, word);
    }

    /// Points `at` at a new text field, which is a byte list holding the string
    /// and its NUL terminator.
    pub fn set_text(&mut self, at: u32, text: &str) {
        let text = text.as_bytes();
        let target = self.alloc((text.len() + 1).div_ceil(8));
        self.set_list(at, target, ELEMENT_SIZE_BYTE, text.len() as u32 + 1);
        let start = target as usize * 8;
        self.bytes[start..start + text.len()].copy_from_slice(text);
    }

    /// Points `at` at a new `List(Text)`, one pointer word per element.
    pub fn set_text_list<'a>(&mut self, at: u32, items: impl ExactSizeIterator<Item = &'a str>) {
        let count = items.len() as u32;
        let target = self.alloc(count as usize);
        self.set_list(at, target, ELEMENT_SIZE_POINTER, count);
        for (index, item) in items.enumerate() {
            self.set_text(target + index as u32, item);
        }
    }

    /// Points `at` at a new `List` of structs, and returns the first word of
    /// the list's elements. Elements are `data_words + pointer_count` words
    /// each, laid out in order.
    pub fn init_struct_list(
        &mut self,
        at: u32,
        count: u32,
        data_words: u16,
        pointer_count: u16,
    ) -> u32 {
        let words_per_element = data_words as usize + pointer_count as usize;
        let total_words = count as usize * words_per_element;
        let tag = self.alloc(total_words + 1);
        self.set_list(at, tag, ELEMENT_SIZE_INLINE_COMPOSITE, total_words as u32);
        // An empty list has no member to take a width from, so its tag
        // describes a zero-sized element.
        let (data_words, pointer_count) = if count == 0 {
            (0, 0)
        } else {
            (data_words, pointer_count)
        };
        self.write_word(
            tag,
            (u64::from(count) << 2)
                | (u64::from(data_words) << 32)
                | (u64::from(pointer_count) << 48),
        );
        tag + 1
    }
}

impl Default for Message {
    fn default() -> Self {
        Self::new()
    }
}
