// Pure adapter logic: makes no EVM calls and is host-testable.
use alloy_primitives::U256;

/// Decodes the return data of a token `balanceOf` call (`None`: the call reverted).
pub fn decode_balance(data: Option<&[u8]>) -> Result<U256, &'static [u8]> {
    match data {
        Some(out) if out.len() >= 32 => Ok(U256::from_be_slice(&out[..32])),
        _ => Err(b"balance_read_failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_call_is_an_error_not_zero() {
        assert_eq!(decode_balance(None), Err(&b"balance_read_failed"[..]));
    }

    #[test]
    fn short_return_data_is_an_error_not_zero() {
        assert_eq!(
            decode_balance(Some(&[0u8; 31])),
            Err(&b"balance_read_failed"[..])
        );
        assert_eq!(decode_balance(Some(&[])), Err(&b"balance_read_failed"[..]));
    }

    #[test]
    fn full_word_is_decoded() {
        let word = U256::from(7u8).to_be_bytes::<32>();
        assert_eq!(decode_balance(Some(&word)), Ok(U256::from(7u8)));
    }
}
