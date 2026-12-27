pub(crate) struct ParsedPrompt {
    pub text: String,
    pub time_ms: Option<u64>,
    /// Number of image uploads before path or size checks, zero for inline readers.
    pub upload_count: usize,
    pub pictures: Vec<ParsedPicture>,
}

pub(crate) struct ParsedPicture {
    pub number: Option<u32>,
    pub media_type: String,
    pub source: ParsedSource,
}

pub(crate) enum ParsedSource {
    Inline {
        offset: u64,
        len: u64,
    },
    // Readers for session-local uploads supply this instead of inline data.
    #[allow(dead_code)]
    Upload {
        path: std::path::PathBuf,
    },
}
