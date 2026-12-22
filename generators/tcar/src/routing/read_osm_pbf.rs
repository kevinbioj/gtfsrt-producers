//! Lecture d'un extrait OpenStreetMap au format PBF.
//!
//! Le format tient en trois enveloppes : le fichier est une suite de blobs, chacun précédé de la longueur
//! de son en-tête sur quatre octets en gros-boutiste ; l'en-tête dit ce que le blob contient et combien il
//! pèse ; le blob, lui, porte des octets bruts ou compressés par zlib. Une fois décompressé, c'est un
//! `PrimitiveBlock` protobuf : une table de chaînes, un facteur d'échelle des coordonnées, et des groupes
//! de nœuds ou de chemins.
//!
//! Tout est décodé à la main : le sous-ensemble utile — six messages, une quinzaine de champs — est figé
//! depuis quinze ans.
//!
//! Ce module ne connaît rien aux routes : il ne fait que rendre des nœuds et des chemins. Le tri, c'est
//! l'outil `build-road-graph` qui le fait.
use std::borrow::Cow;
use std::io::Read;

use anyhow::{Context, Result, bail};
use flate2::read::ZlibDecoder;

use crate::gtfs_rt::proto::Reader;

/// Ce qui reçoit les nœuds et les chemins, au fil de la lecture.
pub trait OsmSink {
    fn node(&mut self, id: i64, latitude: f64, longitude: f64) -> Result<()>;
    fn way(&mut self, way: Way) -> Result<()>;
}

/// Un chemin. Ses nœuds ne se décodent qu'à la demande : un chemin écarté sur ses seuls attributs — neuf
/// sur dix pour un graphe routier — ne coûte pas le décodage de sa géométrie.
pub struct Way<'a> {
    strings: &'a [&'a [u8]],
    keys: Vec<u64>,
    values: Vec<u64>,
    references: &'a [u8],
}

impl Way<'_> {
    pub fn tag(&self, name: &str) -> Option<&[u8]> {
        let string = |rank: u64| self.strings.get(usize::try_from(rank).ok()?).copied();
        let position = self.keys.iter().rposition(|key| string(*key) == Some(name.as_bytes()))?;
        string(*self.values.get(position)?)
    }

    /// Les nœuds du chemin, dans l'ordre.
    pub fn references(&self) -> Result<Vec<i64>> {
        read_deltas(self.references)
    }
}

/// Lit le fichier de bout en bout, une fois.
pub fn read_osm_pbf(file: &[u8], sink: &mut impl OsmSink) -> Result<()> {
    let mut file = Reader { bytes: file };
    while !file.bytes.is_empty() {
        // L'unique entier du format qui ne soit pas un varint : la longueur de l'en-tête qui suit.
        let length = file.take(4).context("Fichier PBF tronqué : en-tête de blob incomplet.")?;
        let length = u32::from_be_bytes([length[0], length[1], length[2], length[3]]);
        let header = file.take(length as usize)?;

        let mut kind: &[u8] = &[];
        let mut blob_length = 0;
        each_field(header, |tag, header| {
            match tag {
                1 => kind = header.delimited()?,
                3 => blob_length = usize::try_from(header.varint()?)?,
                _ => return Ok(false),
            }
            Ok(true)
        })?;
        let blob = file.take(blob_length)?;

        // Le premier blob est un `OSMHeader` : bornes de l'extrait et options du générateur, dont rien
        // ici n'a l'usage. Tout le reste est de la donnée.
        if kind == b"OSMData" {
            read_primitive_block(&inflate(blob)?, sink)?;
        }
    }
    Ok(())
}

/// Parcourt les champs d'un message ; `read` rend faux pour ceux qu'il laisse passer.
fn each_field<'a>(message: &'a [u8], mut read: impl FnMut(u64, &mut Reader<'a>) -> Result<bool>) -> Result<()> {
    let mut reader = Reader { bytes: message };
    while !reader.bytes.is_empty() {
        let key = reader.varint()?;
        if !read(key >> 3, &mut reader)? {
            reader.skip(key & 7)?;
        }
    }
    Ok(())
}

/// Sort les octets d'un `Blob`, décompressés s'il le faut.
fn inflate(blob: &[u8]) -> Result<Cow<'_, [u8]>> {
    let mut content = None;
    each_field(blob, |tag, blob| {
        match tag {
            // `raw` : des blocs non compressés, que certains producteurs émettent encore.
            1 => content = Some(Cow::Borrowed(blob.delimited()?)),
            3 => {
                let mut bytes = Vec::new();
                ZlibDecoder::new(blob.delimited()?).read_to_end(&mut bytes)?;
                content = Some(Cow::Owned(bytes));
            }
            // `lzma_data` (4), `obsolete_bzip2_data` (5), `lz4_data` (6), `zstd_data` (7) : aucun extrait
            // public n'en produit, et les deviner en silence donnerait un graphe amputé sans le dire.
            4..=7 => bail!("Blob PBF compressé autrement qu'en zlib : recomposer l'extrait avec osmium."),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    content.context("Blob PBF sans contenu.")
}

/// L'échelle des coordonnées d'un bloc.
struct BlockScale {
    granularity: i64,
    latitude_offset: i64,
    longitude_offset: i64,
}

impl BlockScale {
    /// Place des coordonnées entières du bloc sur le globe.
    fn place(&self, latitude: i64, longitude: i64) -> (f64, f64) {
        let place = |raw: i64, offset: i64| 1e-9 * (offset + self.granularity * raw) as f64;
        (place(latitude, self.latitude_offset), place(longitude, self.longitude_offset))
    }
}

/// Un bloc décompressé : sa table de chaînes, l'échelle de ses coordonnées, et ses groupes.
///
/// Les groupes sont mis de côté avant d'être lus, et non traités au fil de la rencontre : le facteur
/// d'échelle et les décalages portent les numéros de champ 17, 19 et 20, et arrivent donc APRÈS les
/// groupes dans le flux. Les lire d'abord est la seule façon de placer correctement les nœuds.
fn read_primitive_block(block: &[u8], sink: &mut impl OsmSink) -> Result<()> {
    let mut groups = Vec::new();
    // La table de chaînes du bloc : les attributs n'y renvoient que par leur rang, et « highway » n'est
    // écrit qu'une fois pour les milliers de chemins qui le portent.
    let mut strings: Vec<&[u8]> = Vec::new();
    let mut scale = BlockScale { granularity: 100, latitude_offset: 0, longitude_offset: 0 };

    each_field(block, |tag, block| {
        match tag {
            1 => each_field(block.delimited()?, |tag, table| {
                if tag == 1 {
                    strings.push(table.delimited()?);
                }
                Ok(tag == 1)
            })?,
            2 => groups.push(block.delimited()?),
            17 => scale.granularity = block.varint()? as i64,
            19 => scale.latitude_offset = block.varint()? as i64,
            20 => scale.longitude_offset = block.varint()? as i64,
            _ => return Ok(false),
        }
        Ok(true)
    })?;

    for group in groups {
        each_field(group, |tag, group| {
            match tag {
                // Des nœuds un par un, que plus personne n'émet mais que la spécification admet toujours.
                1 => read_node(group.delimited()?, &scale, sink)?,
                2 => read_dense_nodes(group.delimited()?, &scale, sink)?,
                3 => read_way(group.delimited()?, &strings, sink)?,
                _ => return Ok(false),
            }
            Ok(true)
        })?;
    }
    Ok(())
}

fn read_node(node: &[u8], scale: &BlockScale, sink: &mut impl OsmSink) -> Result<()> {
    let (mut id, mut latitude, mut longitude) = (0, 0, 0);
    each_field(node, |tag, node| {
        match tag {
            1 => id = signed(node.varint()?),
            8 => latitude = signed(node.varint()?),
            9 => longitude = signed(node.varint()?),
            _ => return Ok(false),
        }
        Ok(true)
    })?;

    let (latitude, longitude) = scale.place(latitude, longitude);
    sink.node(id, latitude, longitude)
}

/// Les nœuds « denses » : trois listes parallèles, chacune écrite en ÉCARTS au terme précédent. C'est
/// ce qui fait tenir un extrait départemental en quatre-vingts mégaoctets — les identifiants se
/// suivent, les positions voisinent, et les écarts tiennent sur un ou deux octets là où les valeurs
/// en demanderaient cinq.
///
/// Les trois listes doivent être décodées avant d'émettre quoi que ce soit : rien ne garantit leur
/// ordre d'arrivée dans le flux.
fn read_dense_nodes(dense: &[u8], scale: &BlockScale, sink: &mut impl OsmSink) -> Result<()> {
    let (mut ids, mut latitudes, mut longitudes) = (Vec::new(), Vec::new(), Vec::new());
    each_field(dense, |tag, dense| {
        match tag {
            1 => ids = read_deltas(dense.delimited()?)?,
            8 => latitudes = read_deltas(dense.delimited()?)?,
            9 => longitudes = read_deltas(dense.delimited()?)?,
            // `keys_vals` (10) : les attributs des nœuds, dont le graphe routier n'a que faire.
            _ => return Ok(false),
        }
        Ok(true)
    })?;

    for ((id, latitude), longitude) in ids.into_iter().zip(latitudes).zip(longitudes) {
        let (latitude, longitude) = scale.place(latitude, longitude);
        sink.node(id, latitude, longitude)?;
    }
    Ok(())
}

fn read_way(way: &[u8], strings: &[&[u8]], sink: &mut impl OsmSink) -> Result<()> {
    let mut read = Way { strings, keys: Vec::new(), values: Vec::new(), references: &[] };
    each_field(way, |tag, way| {
        match tag {
            2 => read.keys = read_packed(way.delimited()?)?,
            3 => read.values = read_packed(way.delimited()?)?,
            8 => read.references = way.delimited()?,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    sink.way(read)
}

fn read_packed(packed: &[u8]) -> Result<Vec<u64>> {
    let mut reader = Reader { bytes: packed };
    let mut values = Vec::new();
    while !reader.bytes.is_empty() {
        values.push(reader.varint()?);
    }
    Ok(values)
}

/// Une liste d'entiers, chacun écrit en ÉCART au précédent.
fn read_deltas(packed: &[u8]) -> Result<Vec<i64>> {
    let mut total = 0;
    let values = read_packed(packed)?.into_iter().map(|delta| {
        total += signed(delta);
        total
    });
    Ok(values.collect())
}

/// Un entier signé, replié en positif : le signe passe dans le bit de poids faible, pour qu'un petit écart
/// négatif tienne sur un octet comme son équivalent positif.
fn signed(folded: u64) -> i64 {
    (folded >> 1) as i64 ^ -((folded & 1) as i64)
}
