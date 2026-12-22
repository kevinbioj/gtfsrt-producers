//! De quoi lire un message protobuf champ par champ, sans en décrire la structure.
use anyhow::{Result, bail};

/// Un curseur sur un message protobuf. Chaque champ est précédé d'un varint qui porte son numéro et son type
/// de codage, `(numéro << 3) | type` : c'est ce qui permet de sauter proprement ce qu'on ne connaît pas.
pub struct Reader<'a> {
    pub bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        for shift in (0..70).step_by(7) {
            let Some((&byte, rest)) = self.bytes.split_first() else { bail!("message tronqué") };
            self.bytes = rest;
            if shift < 64 {
                value |= u64::from(byte & 0x7f) << shift;
            }
            if byte < 0x80 {
                return Ok(value);
            }
        }
        bail!("varint invalide")
    }

    pub fn take(&mut self, length: usize) -> Result<&'a [u8]> {
        if length > self.bytes.len() {
            bail!("message tronqué");
        }
        let (head, rest) = self.bytes.split_at(length);
        self.bytes = rest;
        Ok(head)
    }

    pub fn delimited(&mut self) -> Result<&'a [u8]> {
        let length = self.varint()?;
        self.take(usize::try_from(length)?)
    }

    pub fn skip(&mut self, wire: u64) -> Result<()> {
        match wire {
            0 => drop(self.varint()?),
            1 => drop(self.take(8)?),
            2 => drop(self.delimited()?),
            3 => loop {
                let tag = self.varint()?;
                if tag & 7 == 4 {
                    break;
                }
                self.skip(tag & 7)?;
            },
            5 => drop(self.take(4)?),
            _ => bail!("type de champ inconnu"),
        }
        Ok(())
    }
}
