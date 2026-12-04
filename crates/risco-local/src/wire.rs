//! Framing for the authenticated local Risco client. See notices/PyRisco-MIT.txt.
use std::io::{self, ErrorKind};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

fn invalid(description: &'static str) -> io::Error { io::Error::new(ErrorKind::InvalidData, description) }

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
    pub async fn read<R:AsyncRead+Unpin>(&mut self,r:&mut R)->io::Result<(u8,String)> {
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
        let payload=if encoded {let p=&mut body[1..];self.transform(p)?;p} else {&mut body[..]};
        if payload.len()<6{return Err(invalid("short frame"))}
        let (data,check)=payload.split_at(payload.len()-4);
        let received=std::str::from_utf8(check).ok().and_then(|s|u16::from_str_radix(s,16).ok());
        if received!=Some(crc(data))||data.last()!=Some(&23){return Err(invalid("invalid frame integrity"))}
        let text=std::str::from_utf8(&data[..data.len()-1]).map_err(|_|invalid("non-ASCII status"))?;
        if text.starts_with(['N','B']) {return Err(io::Error::new(ErrorKind::PermissionDenied,"panel rejected request"))}
        let prefix=text.get(..2).filter(|s|s.bytes().all(|b|b.is_ascii_digit())).ok_or_else(||invalid("invalid reply identifier"))?;
        self.encoded=encoded;
        Ok((prefix.parse().map_err(|_|invalid("invalid reply identifier"))?,text[2..].to_owned()))
    }
}
