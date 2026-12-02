//! The D-Bus calls needed to read the session keyring's health.

use std::io;
use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const MAX_MESSAGE: usize = 64 * 1024;
const FIXED_HEADER: usize = 16;
const CALL_TIMEOUT: Duration = Duration::from_secs(3);
const METHOD_CALL: u8 = 1;
const METHOD_RETURN: u8 = 2;
const ERROR: u8 = 3;
const SIGNAL: u8 = 4;
const NO_AUTO_START: u8 = 0x02;

const PATH: usize = 1;
const INTERFACE: usize = 2;
const MEMBER: usize = 3;
const ERROR_NAME: usize = 4;
const REPLY_SERIAL: usize = 5;
const DESTINATION: usize = 6;
const SENDER: usize = 7;
const SIGNATURE: usize = 8;
const UNIX_FDS: usize = 9;

const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const SECRETS: &str = "org.freedesktop.secrets";

struct Method {
    member: &'static str,
    destination: &'static str,
    path: Option<&'static str>,
    interface: &'static str,
    args: &'static [&'static str],
    reply: &'static str,
}

const METHODS: [Method; 4] = [
    Method {
        member: "Hello",
        destination: BUS,
        path: Some(BUS_PATH),
        interface: BUS,
        args: &[],
        reply: "s",
    },
    Method {
        member: "NameHasOwner",
        destination: BUS,
        path: Some(BUS_PATH),
        interface: BUS,
        args: &[SECRETS],
        reply: "b",
    },
    Method {
        member: "ReadAlias",
        destination: SECRETS,
        path: Some("/org/freedesktop/secrets"),
        interface: "org.freedesktop.Secret.Service",
        args: &["default"],
        reply: "o",
    },
    Method {
        member: "Get",
        destination: SECRETS,
        path: None,
        interface: "org.freedesktop.DBus.Properties",
        args: &["org.freedesktop.Secret.Collection", "Locked"],
        reply: "v",
    },
];

fn method(member: &str) -> io::Result<&'static Method> {
    METHODS
        .iter()
        .find(|method| method.member == member)
        .ok_or(io::ErrorKind::InvalidInput.into())
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn object_path(path: &str) -> bool {
    path == "/"
        || path.strip_prefix('/').is_some_and(|components| {
            components.split('/').all(|part| {
                !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
        })
}

pub struct Client {
    stream: UnixStream,
    serial: u32,
}

impl Client {
    pub async fn connect(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut client = tokio::time::timeout(CALL_TIMEOUT, async {
            let mut stream = UnixStream::connect(path).await?;
            stream
                .write_all(&external_auth(rustix::process::geteuid().as_raw()))
                .await?;
            let response = read_auth_line(&mut stream).await?;
            let guid = response.strip_prefix(b"OK ").ok_or_else(invalid)?;
            if guid.len() != 32 || !guid.iter().all(u8::is_ascii_hexdigit) {
                return Err(invalid());
            }
            stream.write_all(b"BEGIN\r\n").await?;
            Ok(Self { stream, serial: 0 })
        })
        .await??;
        let Reply::String(name) = client.call("Hello", None).await? else {
            return Err(invalid());
        };
        if !name.starts_with(':') {
            return Err(invalid());
        }
        Ok(client)
    }

    pub async fn call(&mut self, member: &str, collection: Option<&str>) -> io::Result<Reply> {
        let method = method(member)?;
        self.serial = self.serial.checked_add(1).ok_or_else(invalid)?;
        let message = encode_call(self.serial, member, collection)?;
        tokio::time::timeout(CALL_TIMEOUT, async {
            self.stream.write_all(&message).await?;
            loop {
                let frame = read_frame(&mut self.stream).await?;
                // A bus sends a NameAcquired signal after Hello.
                if frame.kind == SIGNAL {
                    frame.fields()?;
                    continue;
                }
                return frame.reply(self.serial, method.reply);
            }
        })
        .await?
    }
}

pub fn external_auth(uid: u32) -> Vec<u8> {
    let mut auth = b"\0AUTH EXTERNAL ".to_vec();
    let hex = b"0123456789abcdef";
    for byte in uid.to_string().bytes() {
        auth.extend_from_slice(&[hex[usize::from(byte >> 4)], hex[usize::from(byte & 15)]]);
    }
    auth.extend_from_slice(b"\r\n");
    auth
}

pub async fn read_auth_line(stream: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    for _ in 0..128 {
        line.push(stream.read_u8().await?);
        if line.ends_with(b"\r\n") {
            line.truncate(line.len() - 2);
            return Ok(line);
        }
    }
    Err(invalid())
}

/// Encode one of the supported calls. Only the collection path for Get is caller-supplied.
pub fn encode_call(serial: u32, member: &str, collection: Option<&str>) -> io::Result<Vec<u8>> {
    let method = method(member)?;
    let path = match (method.path, collection) {
        (Some(path), None) => path,
        (None, Some(path)) if path.len() <= MAX_MESSAGE && object_path(path) => path,
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    };
    let mut message = Message::new(METHOD_CALL, NO_AUTO_START, serial);
    message.text_field(PATH, b'o', path);
    message.text_field(INTERFACE, b's', method.interface);
    message.text_field(MEMBER, b's', method.member);
    message.text_field(DESTINATION, b's', method.destination);
    let mut body = Vec::new();
    for arg in method.args {
        append_text(&mut body, arg);
    }
    message.finish(&"ss"[..method.args.len()], &body)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    String(String),
    ObjectPath(String),
    Bool(bool),
    VariantBool(bool),
}

/// Encode a successful reply for a peer implementing the supported methods.
pub fn encode_reply(serial: u32, reply_serial: u32, reply: Reply) -> io::Result<Vec<u8>> {
    if reply_serial == 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut message = Message::new(METHOD_RETURN, 0, serial);
    message.field(REPLY_SERIAL, b'u');
    message.bytes.extend_from_slice(&reply_serial.to_le_bytes());
    let mut body = Vec::new();
    let signature = match reply {
        Reply::String(text) | Reply::ObjectPath(text) if text.len() > MAX_MESSAGE => {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Reply::String(text) => {
            if text.contains('\0') {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            append_text(&mut body, &text);
            "s"
        }
        Reply::ObjectPath(path) => {
            if !object_path(&path) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            append_text(&mut body, &path);
            "o"
        }
        Reply::Bool(value) => {
            body.extend_from_slice(&u32::from(value).to_le_bytes());
            "b"
        }
        Reply::VariantBool(value) => {
            body.extend_from_slice(&[1, b'b', 0, 0]);
            body.extend_from_slice(&u32::from(value).to_le_bytes());
            "v"
        }
    };
    message.finish(signature, &body)
}

fn pad(bytes: &mut Vec<u8>, alignment: usize) {
    bytes.resize(bytes.len().next_multiple_of(alignment), 0);
}

fn append_text(bytes: &mut Vec<u8>, text: &str) {
    pad(bytes, 4);
    bytes.extend_from_slice(&(text.len() as u32).to_le_bytes());
    bytes.extend_from_slice(text.as_bytes());
    bytes.push(0);
}

struct Message {
    bytes: Vec<u8>,
}

impl Message {
    fn new(kind: u8, flags: u8, serial: u32) -> Self {
        let mut bytes = vec![0; FIXED_HEADER];
        bytes[..4].copy_from_slice(&[b'l', kind, flags, 1]);
        bytes[8..12].copy_from_slice(&serial.to_le_bytes());
        Self { bytes }
    }

    fn field(&mut self, code: usize, signature: u8) {
        pad(&mut self.bytes, 8);
        self.bytes.extend_from_slice(&[code as u8, 1, signature, 0]);
    }

    fn text_field(&mut self, code: usize, signature: u8, text: &str) {
        self.field(code, signature);
        append_text(&mut self.bytes, text);
    }

    fn finish(mut self, signature: &str, body: &[u8]) -> io::Result<Vec<u8>> {
        if !signature.is_empty() {
            self.field(SIGNATURE, b'g');
            self.bytes.push(signature.len() as u8);
            self.bytes.extend_from_slice(signature.as_bytes());
            self.bytes.push(0);
        }
        let fields_len = (self.bytes.len() - FIXED_HEADER) as u32;
        pad(&mut self.bytes, 8);
        if self.bytes.len() + body.len() > MAX_MESSAGE || self.bytes[8..12] == [0; 4] {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.bytes[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
        self.bytes[12..16].copy_from_slice(&fields_len.to_le_bytes());
        self.bytes.extend_from_slice(body);
        Ok(self.bytes)
    }
}

#[derive(Clone, Copy)]
enum ByteOrder {
    Little,
    Big,
}

impl ByteOrder {
    fn uint(self, bytes: [u8; 4]) -> u32 {
        match self {
            Self::Little => u32::from_le_bytes(bytes),
            Self::Big => u32::from_be_bytes(bytes),
        }
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
    order: ByteOrder,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> io::Result<&'a [u8]> {
        let end = self.at.checked_add(len).ok_or_else(invalid)?;
        let value = self.bytes.get(self.at..end).ok_or_else(invalid)?;
        self.at = end;
        Ok(value)
    }

    fn byte(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn uint(&mut self) -> io::Result<u32> {
        self.align(4)?;
        Ok(self.order.uint(self.take(4)?.try_into().unwrap()))
    }

    fn align(&mut self, alignment: usize) -> io::Result<()> {
        let padding = self.at.next_multiple_of(alignment) - self.at;
        if self.take(padding)?.iter().any(|&byte| byte != 0) {
            return Err(invalid());
        }
        Ok(())
    }

    fn text(&mut self, signature: bool) -> io::Result<&'a str> {
        let len = if signature {
            usize::from(self.byte()?)
        } else {
            self.uint()? as usize
        };
        let text = self.take(len)?;
        if self.byte()? != 0 || text.contains(&0) {
            return Err(invalid());
        }
        std::str::from_utf8(text).map_err(|_| invalid())
    }

    fn boolean(&mut self) -> io::Result<bool> {
        match self.uint()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(invalid()),
        }
    }

    fn finished(&self) -> bool {
        self.at == self.bytes.len()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field<'a> {
    Text(&'a str),
    Uint(u32),
}

type Fields<'a> = [Option<Field<'a>>; UNIX_FDS + 1];

pub struct Frame {
    kind: u8,
    order: ByteOrder,
    serial: u32,
    fields_len: usize,
    bytes: Vec<u8>,
}

pub struct Call<'a> {
    pub serial: u32,
    pub member: &'a str,
    pub path: &'a str,
}

pub async fn read_frame(stream: &mut UnixStream) -> io::Result<Frame> {
    let mut fixed = [0; FIXED_HEADER];
    stream.read_exact(&mut fixed).await?;
    let order = match fixed[0] {
        b'l' => ByteOrder::Little,
        b'B' => ByteOrder::Big,
        _ => return Err(invalid()),
    };
    let kind = fixed[1];
    let serial = order.uint(fixed[8..12].try_into().unwrap());
    let body_len = order.uint(fixed[4..8].try_into().unwrap()) as usize;
    let fields_len = order.uint(fixed[12..16].try_into().unwrap()) as usize;
    if fixed[3] != 1
        || serial == 0
        || kind == 0
        || fields_len > MAX_MESSAGE
        || body_len > MAX_MESSAGE
        || FIXED_HEADER + fields_len.next_multiple_of(8) + body_len > MAX_MESSAGE
    {
        return Err(invalid());
    }
    let mut bytes = vec![0; fields_len.next_multiple_of(8) + body_len];
    stream.read_exact(&mut bytes).await?;
    Ok(Frame {
        kind,
        order,
        serial,
        fields_len,
        bytes,
    })
}

impl Frame {
    fn fields(&self) -> io::Result<Fields<'_>> {
        let mut cursor = Cursor {
            bytes: &self.bytes[..self.fields_len],
            at: 0,
            order: self.order,
        };
        let mut fields = [None; UNIX_FDS + 1];
        while !cursor.finished() {
            cursor.align(8)?;
            let code = usize::from(cursor.byte()?);
            let signature = cursor.text(true)?;
            let expected = match code {
                PATH => "o",
                INTERFACE | MEMBER | ERROR_NAME | DESTINATION | SENDER => "s",
                REPLY_SERIAL | UNIX_FDS => "u",
                SIGNATURE => "g",
                _ => signature,
            };
            if code == 0 || signature != expected {
                return Err(invalid());
            }
            let field = match signature {
                "u" => Field::Uint(cursor.uint()?),
                "g" => Field::Text(cursor.text(true)?),
                "s" => Field::Text(cursor.text(false)?),
                "o" => {
                    let path = cursor.text(false)?;
                    if !object_path(path) {
                        return Err(invalid());
                    }
                    Field::Text(path)
                }
                _ => return Err(invalid()),
            };
            if let Some(slot) = fields.get_mut(code) {
                if slot.replace(field).is_some() {
                    return Err(invalid());
                }
            }
        }
        let padding = &self.bytes[self.fields_len..self.fields_len.next_multiple_of(8)];
        if padding.iter().any(|&byte| byte != 0)
            || fields[UNIX_FDS].is_some_and(|field| field != Field::Uint(0))
        {
            return Err(invalid());
        }
        Ok(fields)
    }

    fn body(&self) -> Cursor<'_> {
        Cursor {
            bytes: &self.bytes[self.fields_len.next_multiple_of(8)..],
            at: 0,
            order: self.order,
        }
    }

    /// Decode a supported method call for a peer, including its fixed arguments.
    pub fn call(&self) -> io::Result<Call<'_>> {
        let fields = self.fields()?;
        let (Some(Field::Text(member)), Some(Field::Text(path))) = (fields[MEMBER], fields[PATH])
        else {
            return Err(invalid());
        };
        let method = method(member).map_err(|_| invalid())?;
        let signature =
            (!method.args.is_empty()).then_some(Field::Text(&"ss"[..method.args.len()]));
        if self.kind != METHOD_CALL
            || fields[DESTINATION] != Some(Field::Text(method.destination))
            || fields[INTERFACE] != Some(Field::Text(method.interface))
            || fields[SIGNATURE] != signature
            || method.path.is_some_and(|expected| path != expected)
        {
            return Err(invalid());
        }
        let mut body = self.body();
        for arg in method.args {
            if body.text(false)? != *arg {
                return Err(invalid());
            }
        }
        if !body.finished() {
            return Err(invalid());
        }
        Ok(Call {
            serial: self.serial,
            member,
            path,
        })
    }

    fn reply(&self, serial: u32, signature: &str) -> io::Result<Reply> {
        let fields = self.fields()?;
        if fields[REPLY_SERIAL] != Some(Field::Uint(serial)) {
            return Err(invalid());
        }
        if self.kind == ERROR {
            return Err(io::Error::other("D-Bus call failed"));
        }
        if self.kind != METHOD_RETURN || fields[SIGNATURE] != Some(Field::Text(signature)) {
            return Err(invalid());
        }
        let mut body = self.body();
        let value = match signature {
            "s" => Reply::String(body.text(false)?.into()),
            "o" => {
                let path = body.text(false)?;
                if !object_path(path) {
                    return Err(invalid());
                }
                Reply::ObjectPath(path.into())
            }
            "b" => Reply::Bool(body.boolean()?),
            "v" if body.text(true)? == "b" => Reply::VariantBool(body.boolean()?),
            _ => return Err(invalid()),
        };
        if !body.finished() {
            return Err(invalid());
        }
        Ok(value)
    }
}
