//! Capability-oriented user accounts and `#![no_std]` FIPS 180-4 SHA-256 authentication.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// User privilege role in Tsundoku OS (mapped onto allowed `Shisho` graph capabilities).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum UserRole {
    Admin,
    Standard,
}

impl UserRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Standard => "standard",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "admin" | "root" | "wheel" => Some(Self::Admin),
            "standard" | "user" | "guest" => Some(Self::Standard),
            _ => None,
        }
    }
}

/// Persistent user record stored in `/.users.db` on `BunkoFS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserRecord {
    pub name: String,
    pub uid: u32,
    pub role: UserRole,
    pub salt_hex: String,
    pub hash_hex: String,
    pub home: String,
}

/// In-memory user database backed by `BunkoFS`.
#[derive(Clone, Debug)]
pub struct UserDb {
    pub users: Vec<UserRecord>,
}

impl Default for UserDb {
    fn default() -> Self {
        Self::default_seed()
    }
}

impl UserDb {
    /// Seeds the default Tsundoku OS accounts:
    /// - `user` (uid 1000, `admin`, default password `"tsundoku"`, home `"/user"`)
    /// - `guest` (uid 1001, `standard`, empty password `""`, home `"/guest"`)
    pub fn default_seed() -> Self {
        let user_salt = "7473756e646f6b75";
        let guest_salt = "677565737473616c";
        Self {
            users: alloc::vec![
                UserRecord {
                    name: "user".into(),
                    uid: 1000,
                    role: UserRole::Admin,
                    salt_hex: user_salt.into(),
                    hash_hex: hash_password(user_salt, "tsundoku"),
                    home: "/user".into(),
                },
                UserRecord {
                    name: "guest".into(),
                    uid: 1001,
                    role: UserRole::Standard,
                    salt_hex: guest_salt.into(),
                    hash_hex: hash_password(guest_salt, ""),
                    home: "/guest".into(),
                },
            ],
        }
    }

    /// Parses a newline-delimited user DB (`name:uid:role:salt:hash:home`).
    pub fn parse(text: &str) -> Self {
        let mut users = Vec::new();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() != 6 {
                continue;
            }
            let Ok(uid) = parts[1].parse::<u32>() else {
                continue;
            };
            let Some(role) = UserRole::parse(parts[2]) else {
                continue;
            };
            if !is_valid_username(parts[0]) || parts[3].is_empty() || parts[4].len() != 64 {
                continue;
            }
            users.push(UserRecord {
                name: parts[0].to_string(),
                uid,
                role,
                salt_hex: parts[3].to_string(),
                hash_hex: parts[4].to_string(),
                home: parts[5].to_string(),
            });
        }
        if users.is_empty() {
            Self::default_seed()
        } else {
            Self { users }
        }
    }

    /// Serializes the user DB for persistence on `BunkoFS`.
    pub fn serialize(&self) -> String {
        let mut out = String::from("# Tsundoku OS User Database (name:uid:role:salt:sha256:home)\n");
        for u in &self.users {
            out.push_str(&format!(
                "{}:{}:{}:{}:{}:{}\n",
                u.name,
                u.uid,
                u.role.as_str(),
                u.salt_hex,
                u.hash_hex,
                u.home
            ));
        }
        out
    }

    pub fn find(&self, name: &str) -> Option<&UserRecord> {
        self.users.iter().find(|u| u.name == name)
    }

    pub fn find_mut(&mut self, name: &str) -> Option<&mut UserRecord> {
        self.users.iter_mut().find(|u| u.name == name)
    }

    pub fn authenticate(&self, name: &str, password: &str) -> Option<&UserRecord> {
        let rec = self.find(name)?;
        if verify_password(&rec.salt_hex, password, &rec.hash_hex) {
            Some(rec)
        } else {
            None
        }
    }

    pub fn add_user(
        &mut self,
        name: &str,
        password: &str,
        role: UserRole,
        salt_hex: &str,
    ) -> Result<&UserRecord, &'static str> {
        if !is_valid_username(name) {
            return Err("invalid username (use 1-20 ASCII letters/digits/_/-)");
        }
        if self.find(name).is_some() {
            return Err("user already exists");
        }
        let next_uid = self
            .users
            .iter()
            .map(|u| u.uid)
            .max()
            .unwrap_or(999)
            .saturating_add(1);
        let salt = if salt_hex.is_empty() {
            "5453554e444f4b55"
        } else {
            salt_hex
        };
        self.users.push(UserRecord {
            name: name.to_string(),
            uid: next_uid,
            role,
            salt_hex: salt.to_string(),
            hash_hex: hash_password(salt, password),
            home: format!("/{name}"),
        });
        Ok(self.users.last().expect("just pushed"))
    }

    pub fn remove_user(&mut self, name: &str) -> Result<(), &'static str> {
        let Some(pos) = self.users.iter().position(|u| u.name == name) else {
            return Err("user not found");
        };
        if self.users[pos].role == UserRole::Admin {
            let admin_count = self
                .users
                .iter()
                .filter(|u| u.role == UserRole::Admin)
                .count();
            if admin_count <= 1 {
                return Err("cannot delete the last admin account");
            }
        }
        self.users.remove(pos);
        Ok(())
    }

    pub fn set_password(
        &mut self,
        name: &str,
        new_password: &str,
        salt_hex: &str,
    ) -> Result<(), &'static str> {
        let Some(rec) = self.find_mut(name) else {
            return Err("user not found");
        };
        let salt = if salt_hex.is_empty() {
            "5453554e444f4b55"
        } else {
            salt_hex
        };
        rec.salt_hex = salt.to_string();
        rec.hash_hex = hash_password(salt, new_password);
        Ok(())
    }
}

pub fn is_valid_username(s: &str) -> bool {
    if s.is_empty() || s.len() > 20 {
        return false;
    }
    let bytes = s.as_bytes();
    if !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Computes `SHA-256("{salt_hex}:{password}")` as a 64-char lowercase hex string.
pub fn hash_password(salt_hex: &str, password: &str) -> String {
    let input = format!("{salt_hex}:{password}");
    sha256_hex(input.as_bytes())
}

/// Constant-time comparison of salted SHA-256 password hash.
pub fn verify_password(salt_hex: &str, password: &str, expected_hex: &str) -> bool {
    let actual = hash_password(salt_hex, password);
    let a = actual.as_bytes();
    let b = expected_hex.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Standard FIPS 180-4 SHA-256 digest (pure `#![no_std]`, zero `unsafe`).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256(data);
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xF) as usize] as char);
    }
    s
}
