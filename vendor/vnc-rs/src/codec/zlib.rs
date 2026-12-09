/*
Copyright (c) 2016  whitequark <whitequark@whitequark.org>
Permission is hereby granted, free of charge, to any
person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the
Software without restriction, including without
limitation the rights to use, copy, modify, merge,
publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software
is furnished to do so, subject to the following
conditions:
The above copyright notice and this permission notice
shall be included in all copies or substantial portions
of the Software.
THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
*/

use flate2::{Decompress, FlushDecompress, Status};
use std::io::{self, Read, Result};

pub struct ZlibReader<'a> {
    decompressor: flate2::Decompress,
    input: &'a [u8],
}

impl<'a> ZlibReader<'a> {
    pub fn new(decompressor: flate2::Decompress, input: &'a [u8]) -> ZlibReader<'a> {
        ZlibReader {
            decompressor,
            input,
        }
    }

    pub fn into_inner(self) -> Result<flate2::Decompress> {
        if self.input.is_empty() {
            Ok(self.decompressor)
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "leftover zlib byte data",
            ))
        }
    }

    pub fn read_u8(&mut self) -> std::io::Result<u8> {
        let mut buf = [0; 1];
        self.read_exact(&mut buf)?;
        Ok(buf[0])
    }
}

impl Read for ZlibReader<'_> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        match inflate(&mut self.decompressor, &mut self.input, output)? {
            (Status::Ok, produced) => Ok(produced),
            (Status::BufError, _) => Ok(0),
            (Status::StreamEnd, _) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "zlib stream end",
            )),
        }
    }
}

/// Inflate exactly one Tight rectangle, returning whether its member ended.
pub(super) fn inflate_tight(
    decompressor: &mut Decompress,
    mut input: &[u8],
    mut output: &mut [u8],
) -> Result<bool> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "incorrect Tight zlib length");
    let mut extra = [0];
    loop {
        let remaining = input.len();
        // A full output buffer can leave the flush or trailer unread.
        let probing = output.is_empty();
        let (status, produced) = inflate(
            decompressor,
            &mut input,
            if probing { &mut extra } else { &mut *output },
        )?;
        if probing && produced != 0 {
            return Err(invalid());
        }
        output = &mut output[produced..];
        if status == Status::StreamEnd {
            return if input.is_empty() && output.is_empty() {
                Ok(true)
            } else {
                Err(invalid())
            };
        }
        if probing && input.is_empty() {
            return Ok(false);
        }
        if produced == 0 && input.len() == remaining {
            return Err(invalid());
        }
    }
}

fn inflate(
    decompressor: &mut Decompress,
    input: &mut &[u8],
    output: &mut [u8],
) -> Result<(Status, usize)> {
    let in_before = decompressor.total_in();
    let out_before = decompressor.total_out();
    let status = decompressor
        .decompress(input, output, FlushDecompress::None)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    *input = &input[(decompressor.total_in() - in_before) as usize..];
    Ok((status, (decompressor.total_out() - out_before) as usize))
}
