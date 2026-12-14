//! Canonical wire spellings for AFL content addresses.

pub fn is_sha256_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

pub fn is_digest(value: &str) -> bool {
    let Some((algorithm, hex)) = value.split_once(':') else {
        return false;
    };
    let size = match algorithm {
        "sha1" => 40,
        "sha256" => 64,
        _ => return false,
    };
    hex.len() == size
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactRef<'a> {
    pub digest: &'a str,
    pub media_type: &'a str,
    pub size: u64,
}

impl<'a> ArtifactRef<'a> {
    pub fn parse(value: &'a str) -> Option<Self> {
        let (digest, descriptor) = value.strip_prefix("artifact:")?.split_once('@')?;
        let (media_type, size) = descriptor.rsplit_once(':')?;
        let (kind, subtype) = media_type.split_once('/')?;
        let media_token = |s: &str| {
            !s.is_empty()
                && s.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || b"!#$&^_.+-".contains(&b)
                })
        };
        let length: u64 = size.parse().ok()?;
        (is_digest(digest)
            && media_token(kind)
            && media_token(subtype)
            && length.to_string() == size)
            .then_some(Self {
                digest,
                media_type,
                size: length,
            })
    }
}

impl std::fmt::Display for ArtifactRef<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "artifact:{}@{}:{}",
            self.digest, self.media_type, self.size
        )
    }
}
