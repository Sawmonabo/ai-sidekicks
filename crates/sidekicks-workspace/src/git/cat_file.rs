//! Ordered `git cat-file` answers for object ids and refs, with blob contents read by size.

use memchr::{memchr, memchr_iter};
use sidekicks_contracts::repo::git_reads::GitObjectId;

/// A 64-digit id, the type word, a 20-digit size, two separators and two line ends.
pub(crate) const LONGEST_BLOB_FRAME_BYTES: usize = blob_frame_bytes(64, 20);

/// Why a `cat-file` batch answer did not read.
#[derive(Debug, thiserror::Error)]
pub enum CatFileAnswerError {
    /// A line or a record did not read: which one, counted from zero, and why.
    #[error("git cat-file's answer {position} does not read: {reason}")]
    Unreadable {
        /// The line's or the record's place in the answer, counted from zero.
        position: usize,
        /// What was wrong with it.
        reason: &'static str,
    },
    /// The answer held another count of objects than asked.
    #[error("git cat-file answered {answered} objects for the {asked} asked")]
    OtherCount {
        /// The objects asked.
        asked: usize,
        /// The objects answered.
        answered: usize,
    },
    /// An answer named another object than the one asked in its place.
    #[error("git cat-file answered {answered} where {} was asked", .asked.as_str())]
    OtherObject {
        /// The object asked.
        asked: GitObjectId,
        /// The name the answer gave in its place.
        answered: String,
    },
}

/// The object types in Git's batch headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::EnumString, strum::Display)]
#[strum(serialize_all = "lowercase")]
pub(crate) enum ObjectType {
    /// File contents.
    Blob,
    /// A directory listing.
    Tree,
    /// A commit.
    Commit,
    /// An annotated tag.
    Tag,
}

/// What `cat-file --batch-check` answers of one object in its default format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ObjectAnswer {
    /// git has no such object.
    Missing,
    /// The object, its type word and its size in bytes.
    Found {
        /// The type git names, as `blob` or `commit`.
        object_type: ObjectType,
        /// The object's size in bytes.
        size: u64,
    },
}

/// A blob requested after checking its size, so the reply must match both.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BlobRequest<'a> {
    /// The object to read.
    pub(crate) id: &'a GitObjectId,
    /// The size in bytes returned by `--batch-check`.
    pub(crate) size: u64,
}

impl BlobRequest<'_> {
    /// Bytes occupied by this blob and its framing in a `--batch` reply.
    pub(crate) fn reply_bytes(self) -> u64 {
        let digits = self.size.checked_ilog10().unwrap_or(0) + 1;
        let frame = blob_frame_bytes(self.id.as_str().len(), digits as usize);
        self.size.saturating_add(frame as u64)
    }
}

const fn blob_frame_bytes(id_digits: usize, size_digits: usize) -> usize {
    id_digits + "blob".len() + size_digits + 2 + 2
}

/// The ids `objects` as `cat-file`'s standard input: each on its own line.
pub(crate) fn object_lines<'a>(objects: impl IntoIterator<Item = &'a GitObjectId>) -> Vec<u8> {
    let mut lines = Vec::new();
    for object in objects {
        lines.extend_from_slice(object.as_str().as_bytes());
        lines.push(b'\n');
    }
    lines
}

/// Reads one `--batch-check` answer per requested id. Fails on malformed or out-of-order replies.
pub(crate) fn read_batch_check_answers(
    stdout: &[u8],
    ids: &[&GitObjectId],
) -> Result<Vec<ObjectAnswer>, CatFileAnswerError> {
    batch_check_lines(stdout, ids.len())?
        .zip(ids)
        .enumerate()
        .map(|(position, (line, asked))| {
            let (answered, answer) = read_header(line, position)?;
            check_answered(asked, answered)?;
            Ok(answer)
        })
        .collect()
}

/// Reads the commits named by `refs` in request order. Only a matching `<ref> missing` can omit
/// a commit. Fails on malformed replies or a ref naming a different kind of object.
pub(crate) fn read_commit_refs<const N: usize>(
    stdout: &[u8],
    refs: [&str; N],
) -> Result<[Option<GitObjectId>; N], CatFileAnswerError> {
    let mut commits = std::array::from_fn(|_| None);
    for (position, (line, name)) in batch_check_lines(stdout, N)?.zip(refs).enumerate() {
        let (answered, answer) = read_header(line, position)?;
        match answer {
            ObjectAnswer::Missing if answered == name => {}
            ObjectAnswer::Found {
                object_type: ObjectType::Commit,
                ..
            } => {
                let commit = GitObjectId::new(answered.to_owned()).ok_or(
                    CatFileAnswerError::Unreadable {
                        position,
                        reason: "the commit id is invalid",
                    },
                )?;
                commits[position] = Some(commit);
            }
            ObjectAnswer::Missing | ObjectAnswer::Found { .. } => {
                return Err(CatFileAnswerError::Unreadable {
                    position,
                    reason: "it does not answer the requested commit ref",
                });
            }
        }
    }
    Ok(commits)
}

/// Reads the `--batch` contents of the sized blobs, with `None` for an object now missing.
/// Fails if a record is malformed or the count, order, type or size differs from the request.
pub(crate) fn read_blob_batch<'a>(
    answer: &'a [u8],
    blobs: &[BlobRequest<'_>],
) -> Result<Vec<Option<&'a [u8]>>, CatFileAnswerError> {
    let mut records = Vec::with_capacity(blobs.len());
    let mut rest = answer;
    for (position, blob) in blobs.iter().enumerate() {
        if rest.is_empty() {
            return Err(CatFileAnswerError::OtherCount {
                asked: blobs.len(),
                answered: position,
            });
        }
        let unreadable = |reason| CatFileAnswerError::Unreadable { position, reason };
        let header_end =
            memchr(b'\n', rest).ok_or_else(|| unreadable("its header has no line end"))?;
        let (id, header) = read_header(&rest[..header_end], position)?;
        check_answered(blob.id, id)?;
        rest = &rest[header_end + 1..];
        let ObjectAnswer::Found { object_type, size } = header else {
            records.push(None);
            continue;
        };
        if object_type != ObjectType::Blob || size != blob.size {
            return Err(unreadable(
                "the object type or size changed after the check",
            ));
        }
        // A blob can contain newlines and even the text of another batch header.
        let (contents, remaining) = usize::try_from(size)
            .ok()
            .and_then(|size| rest.split_at_checked(size))
            .ok_or_else(|| unreadable("its contents are shorter than its size"))?;
        rest = remaining
            .strip_prefix(b"\n")
            .ok_or_else(|| unreadable("its contents have no line end after them"))?;
        records.push(Some(contents));
    }
    if !rest.is_empty() {
        return Err(CatFileAnswerError::Unreadable {
            position: blobs.len(),
            reason: "more data follows the last requested blob",
        });
    }
    Ok(records)
}

fn batch_check_lines(
    stdout: &[u8],
    asked: usize,
) -> Result<impl Iterator<Item = &[u8]>, CatFileAnswerError> {
    let answered = memchr_iter(b'\n', stdout).count();
    if !stdout.is_empty() && !stdout.ends_with(b"\n") {
        return Err(CatFileAnswerError::Unreadable {
            position: answered,
            reason: "the last line has no line end",
        });
    }
    if answered != asked {
        return Err(CatFileAnswerError::OtherCount { asked, answered });
    }
    Ok(stdout.split(|&byte| byte == b'\n').take(asked))
}

fn read_header(line: &[u8], position: usize) -> Result<(&str, ObjectAnswer), CatFileAnswerError> {
    let unreadable = |reason| CatFileAnswerError::Unreadable { position, reason };
    let line = std::str::from_utf8(line)
        .ok()
        .ok_or_else(|| unreadable("its header is not text"))?;
    let Some((name, fields)) = line.split_once(' ') else {
        return Err(unreadable("its header lacks an object type"));
    };
    if fields == "missing" {
        return Ok((name, ObjectAnswer::Missing));
    }
    let (object_type, size) = fields
        .split_once(' ')
        .ok_or_else(|| unreadable("its header lacks an object size"))?;
    let object_type = object_type
        .parse()
        .ok()
        .ok_or_else(|| unreadable("its object type is unknown"))?;
    let size = read_size(size).ok_or_else(|| unreadable("its size is no number"))?;
    Ok((name, ObjectAnswer::Found { object_type, size }))
}

fn check_answered(asked: &GitObjectId, answered: &str) -> Result<(), CatFileAnswerError> {
    if answered == asked.as_str() {
        return Ok(());
    }
    Err(CatFileAnswerError::OtherObject {
        asked: asked.clone(),
        answered: answered.to_owned(),
    })
}

// A size written in decimal digits only, so a sign or a space never reads as one.
fn read_size(size: &str) -> Option<u64> {
    let is_decimal = !size.is_empty() && size.bytes().all(|byte| byte.is_ascii_digit());
    size.parse().ok().filter(|_| is_decimal)
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::repo::git_reads::GitObjectId;

    use super::{BlobRequest, read_blob_batch};

    const BLOB_A: &str = "1111111111111111111111111111111111111111";
    const BLOB_B: &str = "2222222222222222222222222222222222222222";
    const GONE: &str = "3333333333333333333333333333333333333333";

    // Fails when the contents are read by line ends (the fake header inside the first blob then
    // reads as a record) or when a blob's last byte is dropped with the line end after it.
    #[test]
    fn batch_records_read_each_blob_by_its_size() {
        let first: Vec<u8> = format!("top\n{BLOB_B} blob 3\nend\n").into_bytes();
        let second: &[u8] = b"\0\xff\n";
        let mut answer = format!("{BLOB_A} blob {}\n", first.len()).into_bytes();
        answer.extend_from_slice(&first);
        answer.push(b'\n');
        answer.extend_from_slice(format!("{BLOB_B} blob {}\n", second.len()).as_bytes());
        answer.extend_from_slice(second);
        answer.push(b'\n');
        answer.extend_from_slice(format!("{GONE} missing\n").as_bytes());

        let [a, b, gone] = [BLOB_A, BLOB_B, GONE]
            .map(|id| GitObjectId::new(id.to_owned()).expect("the test id is valid"));
        let asked = [
            BlobRequest {
                id: &a,
                size: first.len() as u64,
            },
            BlobRequest {
                id: &b,
                size: second.len() as u64,
            },
            BlobRequest { id: &gone, size: 0 },
        ];
        let records = read_blob_batch(&answer, &asked).expect("the records read");

        assert_eq!(records, [Some(first.as_slice()), Some(second), None]);
    }
}
