/// The length prefix counts the type, request id and payload. The limit covers
/// those same bytes. Incomplete input is retained by the transport reader.
#[derive(Debug, Eq, PartialEq)]
pub struct Frame<'a> {
    pub kind: u8,
    pub request_id: u32,
    pub payload: &'a [u8],
}

#[derive(Debug, Eq, PartialEq)]
pub enum FrameError {
    TooShort,
    TooLarge,
}

pub fn decode(input: &[u8], limit: u32) -> Result<Option<(Frame<'_>, usize)>, FrameError> {
    let Some((length, rest)) = input.split_first_chunk::<4>() else {
        return Ok(None);
    };
    let len = u32::from_le_bytes(*length);
    if len < 5 {
        return Err(FrameError::TooShort);
    }
    if len > limit {
        return Err(FrameError::TooLarge);
    }
    let Some(body) = rest.get(..len as usize) else {
        return Ok(None);
    };
    let Some((&kind, fields)) = body.split_first() else {
        return Err(FrameError::TooShort);
    };
    let Some((id, payload)) = fields.split_first_chunk::<4>() else {
        return Err(FrameError::TooShort);
    };
    Ok(Some((
        Frame {
            kind,
            request_id: u32::from_le_bytes(*id),
            payload,
        },
        body.len() + 4,
    )))
}

impl Frame<'_> {
    pub fn encode(&self, limit: u32, output: &mut Vec<u8>) -> Result<(), FrameError> {
        let length = u32::try_from(self.payload.len())
            .ok()
            .and_then(|n| n.checked_add(5))
            .filter(|n| *n <= limit)
            .ok_or(FrameError::TooLarge)?;
        output.extend_from_slice(&length.to_le_bytes());
        output.push(self.kind);
        output.extend_from_slice(&self.request_id.to_le_bytes());
        output.extend_from_slice(self.payload);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handles_fragmentation_and_coalescing() {
        let f = Frame {
            kind: 1,
            request_id: 723,
            payload: b"hello",
        };
        let mut bytes = Vec::new();
        f.encode(10, &mut bytes).unwrap();
        for n in 0..bytes.len() {
            assert_eq!(decode(&bytes[..n], 10), Ok(None));
        }
        let size = bytes.len();
        f.encode(10, &mut bytes).unwrap();
        assert_eq!(decode(&bytes, 10), Ok(Some((f, size))));
        assert_eq!(decode(&bytes[..4], 9), Err(FrameError::TooLarge));
        assert_eq!(decode(&[0; 4], 10), Err(FrameError::TooShort));
    }
}
