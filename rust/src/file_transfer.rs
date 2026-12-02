// SPDX-License-Identifier: MIT

use std::io::{self, Read, Write};
use std::path::Path;

use crate::manifest::{self, Entry, Kind};
use crate::paired::Paired;
use crate::staging::{Batch, VerifiedBatch};

const PROTOCOL: [u8; 4] = *b"EBF1";
const MAX_MANIFEST_BYTES: usize = 512 * 1024;
const READY: u8 = 1;
const FINISH: u8 = 2;
const VERIFIED: u8 = 3;

/// Send one file batch over a dedicated paired connection. A verified batch
/// is ready for use by the destination's native drag, which owns the final drop.
pub fn send<S: Read + Write, R: Read>(
    mut peer: Paired<S>,
    manifest: &[Entry],
    max_bytes: u64,
    mut open_file: impl FnMut(usize) -> io::Result<R>,
) -> io::Result<()> {
    manifest::validate(manifest, max_bytes)?;
    let offer = serde_json::to_vec(manifest).map_err(io::Error::other)?;
    if offer.len() > MAX_MANIFEST_BYTES {
        return Err(invalid("manifest exceeds wire limit"));
    }
    let output = peer.writer();
    output.write_all(&PROTOCOL)?;
    output.write_all(&(offer.len() as u32).to_be_bytes())?;
    output.write_all(&offer)?;
    output.flush()?;
    expect(peer.reader(), READY)?;
    for (index, entry) in manifest.iter().enumerate() {
        if let Kind::File { size, .. } = entry.kind {
            let mut file = open_file(index)?;
            let output = peer.writer();
            let written = io::copy(&mut (&mut file).take(size), output)?;
            if written != size || file.read(&mut [0u8; 1])? != 0 {
                return Err(invalid("source size changed after manifest"));
            }
        }
    }
    peer.writer().write_all(&[FINISH])?;
    peer.writer().flush()?;
    expect(peer.reader(), VERIFIED)
}

pub fn receive<S: Read + Write>(
    mut peer: Paired<S>,
    inbox: &Path,
    max_bytes: u64,
) -> io::Result<VerifiedBatch> {
    let mut header = [0; 4];
    peer.reader().read_exact(&mut header)?;
    if header != PROTOCOL {
        return Err(invalid("unexpected file protocol"));
    }
    peer.reader().read_exact(&mut header)?;
    let manifest_len = u32::from_be_bytes(header) as usize;
    if !(1..=MAX_MANIFEST_BYTES).contains(&manifest_len) {
        return Err(invalid("manifest exceeds wire limit"));
    }
    let mut offer = vec![0; manifest_len];
    peer.reader().read_exact(&mut offer)?;
    let entries: Vec<Entry> = serde_json::from_slice(&offer).map_err(io::Error::other)?;
    let expected_sizes: Vec<_> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match entry.kind {
            Kind::Directory => None,
            Kind::File { size, .. } => Some((index, size)),
        })
        .collect();
    let mut batch = Batch::new(inbox, entries, max_bytes)?;
    peer.writer().write_all(&[READY])?;
    peer.writer().flush()?;

    for (index, size) in expected_sizes {
        batch.receive(index, peer.reader().take(size))?;
    }
    expect(peer.reader(), FINISH)?;
    let ready = batch.complete()?;
    peer.writer().write_all(&[VERIFIED])?;
    peer.writer().flush()?;
    Ok(ready)
}

fn expect(mut input: impl Read, expected: u8) -> io::Result<()> {
    let mut message = [0];
    input.read_exact(&mut message)?;
    if message[0] != expected {
        return Err(invalid("unexpected file transfer acknowledgement"));
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
