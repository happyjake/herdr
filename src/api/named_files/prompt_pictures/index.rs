use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use sha2::{Digest, Sha256};

use super::matcher::{self, Bindings, Key};
use super::parsed::{ParsedPrompt, ParsedSource};
use crate::api::schema::{PromptPicture, PromptTrailAgent};
use crate::platform::named_file::{Facts, FileIdentity};

const PICTURES: usize = 4096;
const PER_PROMPT: usize = 32;
pub(in crate::api::named_files) const MAX_SIZE: u64 = 20_000_000;

#[derive(Clone)]
pub(super) struct Index {
    pub agent: PromptTrailAgent,
    pub path: Arc<PathBuf>,
    identity: FileIdentity,
    key: [u8; 32],
    pub prompts: VecDeque<Arc<Prompt>>,
    first: u64,
    bindings: Bindings,
    pictures: Arc<PictureIndex>,
}

#[derive(Clone, Default)]
struct PictureIndex {
    by_id: HashMap<Arc<str>, Position>,
}

#[derive(Clone, Copy)]
struct Position {
    prompt: u64,
    ordinal: u8,
}

pub(super) struct Prompt {
    time_ms: i64,
    pub pictures: Box<[Picture]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files) struct Picture {
    pub id: Arc<str>,
    pub number: Option<u32>,
    pub size: u32,
    pub source: Source,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files) enum Source {
    Inline {
        offset: u64,
        len: u32,
        digest: [u8; 16],
    },
    Upload(Arc<Upload>),
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::api::named_files) struct Upload {
    pub path: PathBuf,
    pub facts: Facts,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files) struct Found {
    pub path: Arc<PathBuf>,
    pub picture: Picture,
    pub facts: Facts,
    pub group: PromptPicture,
}

impl Index {
    pub fn new(agent: PromptTrailAgent, path: PathBuf, identity: FileIdentity) -> Option<Self> {
        let mut key = [0; 32];
        getrandom::fill(&mut key).ok()?;
        Some(Self {
            agent,
            path: Arc::new(path),
            identity,
            key,
            prompts: VecDeque::new(),
            first: 1,
            bindings: Bindings::default(),
            pictures: Arc::default(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.pictures.by_id.is_empty()
    }

    pub fn key(&self, text: &str, upload_count: usize) -> Key {
        matcher::digest(&self.key, text, upload_count)
    }

    pub fn matching(&self, key: &Key) -> Option<&Prompt> {
        let offset = self.bindings.unique(key)?.checked_sub(self.first)?;
        self.prompts
            .get(usize::try_from(offset).ok()?)
            .map(Arc::as_ref)
    }

    pub fn push(&mut self, prompt: ParsedPrompt, line: &[u8], start: u64) {
        let mut pictures = Vec::new();
        for (ordinal, picture) in prompt.pictures.into_iter().take(PER_PROMPT).enumerate() {
            if !picture.media_type.starts_with("image/") {
                continue;
            }
            let Some((source, size)) = self.source(picture.source, line, start) else {
                continue;
            };
            let mut hash = Sha256::new();
            hash.update(self.key);
            hash.update(self.identity.device.to_le_bytes());
            hash.update(self.identity.inode.to_le_bytes());
            hash.update(start.to_le_bytes());
            hash.update([ordinal as u8]);
            if let Source::Inline { digest, .. } = source {
                hash.update(digest);
            }
            pictures.push(Picture {
                id: format!("pp_{}", URL_SAFE_NO_PAD.encode(&hash.finalize()[..16])).into(),
                number: picture.number,
                source,
                size,
            });
        }
        let key = self.key(&prompt.text, prompt.upload_count);
        // Even an unavailable group contributes to ambiguity. Never
        // publish a smaller group with a different first upload.
        let complete = !pictures.is_empty()
            && (self.agent != PromptTrailAgent::Agy || pictures.len() == prompt.upload_count);
        let position = if complete {
            self.first + self.prompts.len() as u64
        } else {
            0
        };
        if !self.bindings.observe(key, position) || !complete {
            return;
        }
        while self.pictures.by_id.len() + pictures.len() > PICTURES {
            let Some(old) = self.prompts.pop_front() else {
                break;
            };
            self.first += 1;
            for picture in &old.pictures {
                let table = Arc::make_mut(&mut self.pictures);
                table.by_id.remove(&picture.id);
            }
        }
        for (ordinal, picture) in pictures.iter().enumerate() {
            let position = Position {
                prompt: position,
                ordinal: ordinal as u8,
            };
            let table = Arc::make_mut(&mut self.pictures);
            table.by_id.insert(picture.id.clone(), position);
        }
        self.prompts.push_back(Arc::new(Prompt {
            time_ms: prompt.time_ms.unwrap_or_default() as i64,
            pictures: pictures.into_boxed_slice(),
        }));
    }

    fn source(&self, source: ParsedSource, line: &[u8], start: u64) -> Option<(Source, u32)> {
        match source {
            ParsedSource::Inline { offset, len } => {
                let at = usize::try_from(offset.checked_sub(start)?).ok()?;
                let data = line.get(at..)?.get(..usize::try_from(len).ok()?)?;
                let size = decoded_size(data)?;
                Some((
                    Source::Inline {
                        offset,
                        len: len as u32,
                        digest: fingerprint(data),
                    },
                    size,
                ))
            }
            ParsedSource::Upload { path } if self.agent == PromptTrailAgent::Agy => {
                let dir = crate::prompt_trail::agy_upload_dir(&self.path)?;
                if path.parent() != Some(dir.as_path()) || !path.is_absolute() {
                    return None;
                }
                let path = dir.join(Path::new(path.file_name()?));
                let facts = crate::platform::named_file::inspect(&path).ok()?;
                if !(1..=MAX_SIZE).contains(&facts.size) {
                    return None;
                }
                Some((
                    Source::Upload(Arc::new(Upload { path, facts })),
                    facts.size as u32,
                ))
            }
            _ => None,
        }
    }

    fn at(&self, pos: Position) -> Option<(&Prompt, &Picture)> {
        let prompt = self
            .prompts
            .get(usize::try_from(pos.prompt.checked_sub(self.first)?).ok()?)?;
        Some((prompt, prompt.pictures.get(pos.ordinal as usize)?))
    }

    pub fn find(&self, id: &str) -> Option<Found> {
        let pos = *self.pictures.by_id.get(id)?;
        let (prompt, picture) = self.at(pos)?;
        let group = PromptPicture {
            index: pos.ordinal as usize,
            ids: prompt.pictures.iter().map(|p| p.id.to_string()).collect(),
        };
        let facts = Facts {
            identity: self.identity,
            size: picture.size.into(),
            modified_ms: prompt.time_ms,
            changed_ns: i128::from_le_bytes(fingerprint(id.as_bytes())),
        };
        Some(Found {
            path: self.path.clone(),
            picture: picture.clone(),
            facts,
            group,
        })
    }
}

pub(in crate::api::named_files) fn fingerprint(data: &[u8]) -> [u8; 16] {
    let mut digest = [0; 16];
    digest.copy_from_slice(&Sha256::digest(data)[..16]);
    digest
}

fn decoded_size(data: &[u8]) -> Option<u32> {
    if data.is_empty() || !data.len().is_multiple_of(4) {
        return None;
    }
    let padding = if data.ends_with(b"==") {
        2
    } else {
        usize::from(data.ends_with(b"="))
    };
    let size = data.len() / 4 * 3 - padding;
    (size <= MAX_SIZE as usize
        && data[..data.len() - padding]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/')))
    .then_some(size as u32)
}

#[cfg(test)]
impl Index {
    pub(super) fn shares_picture_index(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.pictures, &other.pictures)
    }

    // Count the allocated slots, including the spare slots and one control
    // byte per hash bucket. Allocator bookkeeping is platform-specific.
    pub(super) fn held_bytes(&self) -> usize {
        use std::mem::{size_of, size_of_val};
        let buckets = |capacity: usize| capacity.next_power_of_two();
        size_of_val(self)
            + self.bindings.allocated_bytes()
            + self.path.capacity()
            + size_of::<PathBuf>()
            + size_of::<PictureIndex>()
            + 2 * size_of::<usize>()
            + self.prompts.capacity() * size_of::<Arc<Prompt>>()
            + self.prompts.len() * (size_of::<Prompt>() + 2 * size_of::<usize>())
            + buckets(self.pictures.by_id.capacity()) * (size_of::<(Arc<str>, Position)>() + 1)
            + self
                .prompts
                .iter()
                .map(|p| size_of_val(&*p.pictures))
                .sum::<usize>()
            + self
                .pictures
                .by_id
                .keys()
                .map(|key| key.len() + 2 * size_of::<usize>())
                .sum::<usize>()
    }
}
