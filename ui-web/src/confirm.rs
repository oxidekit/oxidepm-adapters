//! Single-use confirmations tied to the current access key.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::guard;

pub const EXPIRES_IN: u64 = 300;
const LIFETIME: Duration = Duration::from_secs(EXPIRES_IN);
const MAX_TOKENS: usize = 64;
const TOKEN_BYTES: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Generation(u64);

#[derive(Default)]
pub struct Confirmations {
    generation: u64,
    tokens: VecDeque<([u8; TOKEN_BYTES], Instant)>,
}

impl Confirmations {
    pub fn generation(&self) -> Generation {
        Generation(self.generation)
    }

    pub fn rotate(&mut self) {
        self.generation += 1;
        self.tokens.clear();
    }

    pub fn mint(
        &mut self,
        generation: Generation,
        now: Instant,
    ) -> Result<Option<String>, getrandom::Error> {
        if generation != self.generation() {
            return Ok(None);
        }
        let mut random = [0; TOKEN_BYTES / 2];
        getrandom::getrandom(&mut random)?;
        let hex = b"0123456789abcdef";
        let mut token = [0; TOKEN_BYTES];
        let (pairs, _) = token.as_chunks_mut::<2>();
        for (byte, pair) in random.into_iter().zip(pairs) {
            pair[0] = hex[usize::from(byte >> 4)];
            pair[1] = hex[usize::from(byte & 15)];
        }
        self.expire(now);
        if self.matches(&token).is_some() {
            // Even a random collision must leave only a single use.
            return Ok(None);
        }
        if self.tokens.len() == MAX_TOKENS {
            self.tokens.pop_front();
        }
        self.tokens.push_back((token, now));
        Ok(Some(
            String::from_utf8(token.to_vec()).expect("hex is ASCII"),
        ))
    }

    pub fn consume(&mut self, generation: Generation, candidate: &[u8], now: Instant) -> bool {
        if generation != self.generation() || candidate.len() != TOKEN_BYTES {
            return false;
        }
        self.expire(now);
        self.matches(candidate)
            .and_then(|index| self.tokens.remove(index))
            .is_some()
    }

    fn expire(&mut self, now: Instant) {
        self.tokens
            .retain(|(_, issued)| now.saturating_duration_since(*issued) < LIFETIME);
    }

    fn matches(&self, candidate: &[u8]) -> Option<usize> {
        let mut matched = None;
        for (index, (token, _)) in self.tokens.iter().enumerate() {
            if guard::same(token, candidate) {
                matched = Some(index);
            }
        }
        matched
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_confirmation_expires_at_the_deadline() {
        let mut keys = Confirmations::default();
        let now = Instant::now();
        let generation = keys.generation();
        let live = keys.mint(generation, now).unwrap().unwrap();
        let expired = keys.mint(generation, now).unwrap().unwrap();
        assert!(keys.consume(
            generation,
            live.as_bytes(),
            now + LIFETIME - Duration::from_millis(1)
        ));
        assert!(!keys.consume(generation, expired.as_bytes(), now + LIFETIME));
    }

    #[test]
    fn a_confirmation_can_be_used_once() {
        let mut keys = Confirmations::default();
        let now = Instant::now();
        let generation = keys.generation();
        let token = keys.mint(generation, now).unwrap().unwrap();
        assert!(!keys.consume(generation, b"short", now));
        assert!(!keys.consume(generation, b"zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz", now));
        assert!(keys.consume(generation, token.as_bytes(), now));
        assert!(!keys.consume(generation, token.as_bytes(), now));
    }

    #[test]
    fn the_oldest_confirmation_is_evicted_at_capacity() {
        let mut keys = Confirmations::default();
        let now = Instant::now();
        let generation = keys.generation();
        let tokens: Vec<_> = (0..=MAX_TOKENS)
            .map(|_| keys.mint(generation, now).unwrap().unwrap())
            .collect();
        assert_eq!(keys.tokens.len(), MAX_TOKENS);
        assert!(!keys.consume(generation, tokens[0].as_bytes(), now));
        assert!(keys.consume(generation, tokens[1].as_bytes(), now));
        assert!(keys.consume(generation, tokens[MAX_TOKENS].as_bytes(), now));
    }

    #[test]
    fn a_previous_generation_cannot_mint_or_consume() {
        let mut keys = Confirmations::default();
        let now = Instant::now();
        let previous = keys.generation();
        let old_token = keys.mint(previous, now).unwrap().unwrap();
        keys.rotate();
        let current = keys.generation();
        assert!(keys.tokens.is_empty());
        assert!(keys.mint(previous, now).unwrap().is_none());
        let token = keys.mint(current, now).unwrap().unwrap();
        assert!(!keys.consume(current, old_token.as_bytes(), now));
        assert!(!keys.consume(previous, token.as_bytes(), now));
        assert!(keys.consume(current, token.as_bytes(), now));
    }
}
