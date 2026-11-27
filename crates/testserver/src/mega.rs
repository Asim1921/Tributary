//! A stand-in for MEGA: its API at `g.api.mega.co.nz`, asked with a POST as MEGA's site
//! does, and its file servers, which send files encrypted with AES-128 in counter mode.
//! Reached with this server as the proxy, as the other share sites are.
//!
//! Every file is encrypted with one test key, the bytes 0 to 31, which is
//! `AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8` in a link. The API knows:
//!
//! | Handle | Answer |
//! |--------|--------|
//! | `TestFile01` | 3 MiB, seed 21, named `Holiday film.mp4` |
//! | `Taken01` | `-11`, taken down |
//! | `Quota01` | `-17`, over the transfer allowance |
//! | anything else | `-9`, no such file |

use aes::cipher::{BlockCipherEncrypt, KeyInit};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// The 32 bytes a test link carries after its `#`.
fn link_key() -> [u8; 32] {
    let mut key = [0u8; 32];
    for (index, byte) in key.iter_mut().enumerate() {
        *byte = index as u8;
    }
    key
}

fn key_and_nonce() -> ([u8; 16], [u8; 8]) {
    let link = link_key();
    let mut key = [0u8; 16];
    for (index, byte) in key.iter_mut().enumerate() {
        *byte = link[index] ^ link[index + 16];
    }
    let mut nonce = [0u8; 8];
    nonce.copy_from_slice(&link[16..24]);
    (key, nonce)
}

/// Encrypts `data`, which sits `offset` bytes into the file, as MEGA's file servers send
/// it. Written independently of the client's decryption.
pub fn encrypt(data: &mut [u8], offset: u64) {
    let (key, nonce) = key_and_nonce();
    let cipher = aes::Aes128::new(&key.into());
    for (index, byte) in data.iter_mut().enumerate() {
        let position = offset + index as u64;
        let mut counter = [0u8; 16];
        counter[..8].copy_from_slice(&nonce);
        counter[8..].copy_from_slice(&(position / 16).to_be_bytes());
        let mut keystream = aes::Block::from(counter);
        cipher.encrypt_block(&mut keystream);
        *byte ^= keystream[(position % 16) as usize];
    }
}

/// A file's attributes as MEGA keeps them: `MEGA{"n":…}`, zero-padded, in CBC with no IV.
fn attributes(name: &str) -> String {
    let (key, _) = key_and_nonce();
    let cipher = aes::Aes128::new(&key.into());
    let mut plain = format!(r#"MEGA{{"n":"{name}"}}"#).into_bytes();
    plain.resize(plain.len().div_ceil(16) * 16, 0);
    let mut previous = [0u8; 16];
    let mut out = Vec::new();
    for chunk in plain.chunks(16) {
        let mut block = [0u8; 16];
        for index in 0..16 {
            block[index] = chunk[index] ^ previous[index];
        }
        let mut block = aes::Block::from(block);
        cipher.encrypt_block(&mut block);
        previous = block.into();
        out.extend_from_slice(&previous);
    }
    URL_SAFE_NO_PAD.encode(out)
}

/// The API's answer to a request body such as `[{"a":"g","g":1,"p":"TestFile01"}]`.
pub fn api_answer(body: &str) -> String {
    let handle = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|request| request.get(0)?.get("p")?.as_str().map(str::to_owned))
        .unwrap_or_default();
    match handle.as_str() {
        "TestFile01" => serde_json::json!([{
            "s": 3 << 20,
            "at": attributes("Holiday film.mp4"),
            "msd": 1,
            "g": "http://gfs.userstorage.mega.co.nz/dl/temporary-token/TestFile01",
        }])
        .to_string(),
        "Taken01" => "[-11]".to_owned(),
        "Quota01" => "[-17]".to_owned(),
        _ => "[-9]".to_owned(),
    }
}

/// The test file a download address on the stand-in file server stands for.
pub fn file_for(path: &str) -> Option<(&'static str, &'static str)> {
    path.ends_with("/TestFile01")
        .then_some(("3M.bin", "seed=21&encrypt=1"))
}
