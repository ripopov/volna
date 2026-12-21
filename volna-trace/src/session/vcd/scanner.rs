//! Keep a command contiguous across reads so changes can borrow both value and ID.

use super::Progress;
use crate::remote::memory::Reservation;
use anyhow::{Context, Result, ensure};
use std::io::Read;
use std::ops::Range;

const BLOCK: usize = 32 * 1024;

pub(super) struct Scanner<'a, 'p> {
    input: &'a mut dyn Read,
    progress: &'a mut Progress<'p>,
    scratch: Reservation,
    buffer: Vec<u8>,
    start: usize,
    cursor: usize,
    offset: u64,
    eof: bool,
}

impl<'a, 'p> Scanner<'a, 'p> {
    pub fn new(
        input: &'a mut dyn Read,
        progress: &'a mut Progress<'p>,
        scratch: Reservation,
    ) -> Self {
        Self {
            input,
            progress,
            scratch,
            buffer: Vec::new(),
            start: 0,
            cursor: 0,
            offset: 0,
            eof: false,
        }
    }

    pub fn position(&self) -> u64 {
        self.offset + self.cursor as u64
    }

    pub fn checkpoint(&mut self) -> Result<()> {
        let position = self.position();
        (self.progress)(position, None)
    }

    fn refill(&mut self) -> Result<()> {
        let consumed = self.start;
        self.buffer.copy_within(consumed.., 0);
        self.buffer.truncate(self.buffer.len() - consumed);
        self.cursor -= consumed;
        self.offset += consumed as u64;
        self.start = 0;
        let len = self.buffer.len();
        self.checkpoint()?;
        if len == self.buffer.capacity() {
            let target = BLOCK.max(len.checked_mul(2).context("VCD command too large")?);
            self.scratch
                .grow((target - self.buffer.capacity()) as u64)?;
            self.buffer.try_reserve_exact(target - len)?;
        }
        self.buffer
            .resize(self.buffer.capacity().min(len + BLOCK), 0);
        let n = self.input.read(&mut self.buffer[len..])?;
        self.buffer.truncate(len + n);
        self.eof = n == 0;
        Ok(())
    }

    fn word(&mut self, retain: bool) -> Result<Option<Range<usize>>> {
        loop {
            while self.cursor < self.buffer.len() && self.buffer[self.cursor].is_ascii_whitespace()
            {
                self.cursor += 1;
            }
            if !retain {
                self.start = self.cursor;
            }
            if self.cursor < self.buffer.len() {
                break;
            }
            if self.eof {
                return Ok(None);
            }
            self.refill()?;
        }
        let begin = self.cursor - self.start;
        loop {
            while self.cursor < self.buffer.len() && !self.buffer[self.cursor].is_ascii_whitespace()
            {
                self.cursor += 1;
            }
            if self.cursor < self.buffer.len() || self.eof {
                return Ok(Some(begin..self.cursor - self.start));
            }
            self.refill()?;
        }
    }

    pub fn required(&mut self) -> Result<&[u8]> {
        let range = self.word(false)?.context("truncated VCD command")?;
        Ok(&self.buffer[self.start..][range])
    }

    pub fn end(&mut self) -> Result<()> {
        ensure!(self.required()? == b"$end", "expected $end");
        Ok(())
    }

    pub fn skip_comment(&mut self) -> Result<()> {
        while self.required()? != b"$end" {}
        Ok(())
    }

    pub fn change(&mut self) -> Result<Option<(&[u8], &[u8])>> {
        let Some(first) = self.word(false)? else {
            return Ok(None);
        };
        let second = match self.buffer[self.start] {
            b'b' | b'B' | b'r' | b'R' | b's' | b'S' => {
                self.word(true)?.context("missing VCD identifier")?
            }
            _ => 0..0,
        };
        let command = &self.buffer[self.start..];
        Ok(Some((&command[first], &command[second])))
    }
}
