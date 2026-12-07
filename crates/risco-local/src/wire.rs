//! Framing for the authenticated local Risco client. See notices/PyRisco-MIT.txt.
use std::io::{self, ErrorKind};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

fn invalid(description: &'static str) -> io::Error { io::Error::new(ErrorKind::InvalidData, description) }

// Negative replies can arrive without a transaction number. There is at most one
// command outstanding. Classify the refusal separately from a damaged stream.
#[derive(Debug)]
pub(crate) struct Rejected;
impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("panel declined command")
    }
}
impl std::error::Error for Rejected {}
fn rejection(reply: &str) -> io::Error {
    let kind = if reply == "N16" { ErrorKind::WouldBlock } else { ErrorKind::ConnectionRefused };
    io::Error::new(kind, Rejected)
}
pub(crate) fn is_rejection(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|cause| cause.is::<Rejected>())
}

fn crc(bytes: &[u8]) -> u16 {
    let mut value = u16::MAX;
    for &byte in bytes {
        value ^= u16::from(byte);
        for _ in 0..8 {
            value = if value & 1 != 0 { (value >> 1) ^ 0xa001 } else { value >> 1 };
        }
    }
    value
}

pub(crate) struct Frame {
    pub id: u8,
    value: String,
    encoded: bool,
}

#[derive(Default)]
pub(crate) struct Codec {
    mask: Option<Vec<u8>>,
    encoded: bool,
    // Partial frames stay with this session across read cancellation.
    body: Vec<u8>, escaped: bool, started: bool,
}
impl Codec {
    pub fn identify(&mut self, mut id:u16) {
        self.mask=Some((0..255).map(|_|{
            let bit=(id & 0x8016).count_ones() as u16 & 1;
            id=(id<<1)|bit;
            id as u8
        }).collect());
    }
    fn transform(&self,bytes:&mut [u8])->io::Result<()> {
        let mask=self.mask.as_ref().ok_or_else(||invalid("panel identity required"))?;
        if bytes.len()>mask.len(){return Err(invalid("encoded frame too large"))}
        for (value,key) in bytes.iter_mut().zip(mask){*value^=key;}
        Ok(())
    }
    pub async fn send<W:AsyncWrite+Unpin>(&self, w:&mut W,id:u8,message:&str)->io::Result<()> {
        let mut data=format!("{id:02}{message}\x17").into_bytes();
        data.extend_from_slice(format!("{:04X}",crc(&data)).as_bytes());
        let mut frame=vec![2];
        if self.encoded{self.transform(&mut data)?;frame.push(17);}
        for byte in data {if matches!(byte,2|3|16){frame.push(16)} frame.push(byte);}
        frame.push(3);
        w.write_all(&frame).await
    }
    pub fn accept(&mut self, frame: Frame) -> io::Result<String> {
        self.encoded = frame.encoded;
        if !frame.value.contains('=') && frame.value.starts_with(['N', 'B']) {
            return Err(rejection(&frame.value));
        }
        Ok(frame.value)
    }
    pub async fn read<R:AsyncRead+Unpin>(&mut self,r:&mut R)->io::Result<Option<Frame>> {
        loop {
            let b=r.read_u8().await?;
            if !self.started {
                if b!=2 {return Err(invalid("invalid frame start"))}
                self.started=true;continue
            }
            if self.escaped {
                if !matches!(b,2|3|16){return Err(invalid("invalid escape"))}
                self.body.push(b);self.escaped=false;
            }else{match b {
                16=>{self.escaped=true;continue},2=>return Err(invalid("unexpected frame start")),
                3=>break,_=>self.body.push(b),
            }}
            if self.body.len()>4096{return Err(invalid("oversize frame"))}
        }
        self.started=false;
        let mut body=std::mem::take(&mut self.body);
        let encoded=body.first()==Some(&17);
        // A panel can retain encryption from its previous TCP connection. Only a
        // fresh clear RID can establish this connection's identity and codec.
        if encoded && self.mask.is_none() {
            return Ok(None);
        }
        let payload=if encoded {let p=&mut body[1..];self.transform(p)?;p} else {&mut body[..]};
        if payload.len()<6{return Err(invalid("short frame"))}
        let (data,check)=payload.split_at(payload.len()-4);
        let received=std::str::from_utf8(check).ok().and_then(|s|u16::from_str_radix(s,16).ok());
        if received!=Some(crc(data))||data.last()!=Some(&23){return Err(invalid("invalid frame integrity"))}
        let text=std::str::from_utf8(&data[..data.len()-1]).map_err(|_|invalid("non-ASCII status"))?;
        if text.starts_with(['N','B']) {return Err(rejection(text))}
        let prefix=text.get(..2).filter(|s|s.bytes().all(|b|b.is_ascii_digit())).ok_or_else(||invalid("invalid reply identifier"))?;
        Ok(Some(Frame {
            id: prefix.parse().map_err(|_|invalid("invalid reply identifier"))?,
            value: text[2..].to_owned(),
            encoded,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame(text: &str) -> Vec<u8> {
        let mut data = format!("{text}\x17").into_bytes();
        data.extend_from_slice(format!("{:04X}", crc(&data)).as_bytes());
        let mut out = vec![2];
        out.extend(data);
        out.push(3);
        out
    }
    #[tokio::test(flavor = "current_thread")]
    async fn refusal_without_a_transaction_number_is_a_rejection_not_a_broken_stream() {
        let mut codec = Codec::default();
        let bytes = [frame("N19"), frame("N16"), frame("05ACK")].concat();
        let mut input = &bytes[..];
        let refused = codec.read(&mut input).await.err().expect("refusal");
        assert!(is_rejection(&refused) && refused.kind() == ErrorKind::ConnectionRefused);
        let busy = codec.read(&mut input).await.err().expect("busy");
        assert!(is_rejection(&busy) && busy.kind() == ErrorKind::WouldBlock);
        // The stream stays usable after a refusal.
        let ack = codec.read(&mut input).await.unwrap().expect("clear frame");
        assert_eq!((ack.id, codec.accept(ack).unwrap()), (5, "ACK".to_owned()));
    }
    #[tokio::test(flavor = "current_thread")]
    async fn numbered_refusal_is_rejected_on_accept() {
        let mut codec = Codec::default();
        let bytes = frame("07N05");
        let reply = codec.read(&mut &bytes[..]).await.unwrap().unwrap();
        assert_eq!(reply.id, 7);
        assert!(is_rejection(&codec.accept(reply).unwrap_err()));
    }
}
