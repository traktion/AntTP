use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{Read, Seek};
use std::mem::size_of;
use ant_core::data::XorName;
use bytes::Bytes;
use hex::FromHex;
use log::{debug, error};
use saorsa_pqc::api::sig::MlDsaSecretKey;
use saorsa_pqc::ml_dsa_65;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use crate::model::path_detail::{PathDetail, PathDetailType};

/// Signature of a file in an archive index. Stored as raw bytes when it is valid lowercase hex
/// (halving memory for 3,309-byte ML-DSA-65 signatures), or as the original text otherwise so
/// non-canonical values still mark the file as signed and round-trip when the archive is rebuilt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArchiveSignature {
    #[serde(with = "boxed_bytes")]
    Bytes(Box<[u8]>),
    Text(String),
}

impl ArchiveSignature {
    pub fn from_index(signature: &str) -> Self {
        if !signature.bytes().any(|b| b.is_ascii_uppercase())
            && let Ok(bytes) = hex::decode(signature)
        {
            Self::Bytes(bytes.into_boxed_slice())
        } else {
            Self::Text(signature.to_string())
        }
    }

    pub fn to_hex(&self) -> String {
        match self {
            Self::Bytes(bytes) => hex::encode(bytes),
            Self::Text(text) => text.clone(),
        }
    }

    fn heap_size(&self) -> usize {
        match self {
            Self::Bytes(bytes) => bytes.len(),
            Self::Text(text) => text.capacity(),
        }
    }
}

/// Serialises a `Box<[u8]>` as MessagePack binary rather than a sequence of integers.
mod boxed_bytes {
    use std::fmt;
    use serde::{Deserializer, Serializer};
    use serde::de::{self, SeqAccess, Visitor};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(bytes)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Box<[u8]>, D::Error> {
        struct BytesVisitor;
        impl<'de> Visitor<'de> for BytesVisitor {
            type Value = Box<[u8]>;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a byte buffer")
            }
            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                Ok(v.to_vec().into_boxed_slice())
            }
            fn visit_byte_buf<E: de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
                Ok(v.into_boxed_slice())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut vec = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(byte) = seq.next_element()? {
                    vec.push(byte);
                }
                Ok(vec.into_boxed_slice())
            }
        }
        deserializer.deserialize_byte_buf(BytesVisitor)
    }
}

#[derive(Clone)]
pub struct Archive {
    entries: Vec<DataAddressOffset>,
    path_index: HashMap<String, usize>,
    memory_size: usize,
}

impl Serialize for Archive {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.entries.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Archive {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries = Vec::<DataAddressOffset>::deserialize(deserializer)?;
        Ok(Self::new(entries))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DataAddressOffset {
    /// Address of the data holding the file: the tar, as files are read from within it.
    pub data_address: XorName,
    /// Address of the file content, should it be stored in isolation (from the index). It
    /// identifies the content, but the file is not retrieved from this address.
    #[serde(default)]
    pub content_address: Option<XorName>,
    pub path: String,
    pub offset: u64,
    pub size: u64,
    pub modified: u64,
    pub signature: Option<ArchiveSignature>,
    /// Address of the identity document holding the key that made the signature, as the index
    /// says. It is not signed: the signature is only valid for the key of the right document.
    #[serde(default)]
    pub signer_document: Option<String>,
}

impl DataAddressOffset {
    pub fn signature_hex(&self) -> Option<String> {
        self.signature.as_ref().map(ArchiveSignature::to_hex)
    }

    fn heap_size(&self) -> usize {
        self.path.capacity()
            + self.signature.as_ref().map_or(0, ArchiveSignature::heap_size)
            + self.signer_document.as_ref().map_or(0, String::capacity)
    }
}

/// What signs the files added to an archive: the app key, and the address of its identity
/// document, if it has one.
#[derive(Clone)]
pub struct FileSigner {
    pub secret_key: MlDsaSecretKey,
    pub document: Option<String>,
}

impl FileSigner {
    /// The end of the index line of a file: its `xorname`, signature and document address.
    /// Only the `xorname` is signed, so the signature is the same as for the file on its own.
    fn sign(&self, xor_name: &XorName) -> String {
        let signature = ml_dsa_65().sign(&self.secret_key, xor_name).unwrap();
        let signed = format!("{} {}", hex::encode(xor_name), hex::encode(signature.to_bytes()));
        match &self.document {
            Some(document) => format!("{} {}", signed, document),
            None => signed,
        }
    }
}

/// What the index of an existing archive says of the content of a file in it, which is kept when
/// the archive is changed. Signing it again would claim the files of other signers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeptSignature(Option<(XorName, String, Option<String>)>);

impl KeptSignature {
    fn of(file: &DataAddressOffset) -> Self {
        KeptSignature(file.content_address.zip(file.signature_hex())
            .map(|(content_address, signature)| (content_address, signature, file.signer_document.clone())))
    }

    /// The end of the index line of the file. The signed `xorname` is kept even if it isn't that
    /// of the content, so that the file is still not verified.
    fn index_fields(&self, xor_name: &XorName) -> String {
        match &self.0 {
            Some((content_address, signature, Some(document))) => format!("{} {} {}", hex::encode(content_address), signature, document),
            Some((content_address, signature, None)) => format!("{} {}", hex::encode(content_address), signature),
            None => hex::encode(xor_name),
        }
    }
}

impl Archive {
    pub fn new(mut entries: Vec<DataAddressOffset>) -> Self {
        entries.shrink_to_fit();
        let mut path_index = HashMap::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            path_index.insert(entry.path.clone(), index);
        }
        path_index.shrink_to_fit();
        let memory_size = Self::estimate_memory_size(&entries, &path_index);
        Archive { entries, path_index, memory_size }
    }

    fn estimate_memory_size(entries: &Vec<DataAddressOffset>, path_index: &HashMap<String, usize>) -> usize {
        let entries_bytes = entries.capacity() * size_of::<DataAddressOffset>()
            + entries.iter().map(DataAddressOffset::heap_size).sum::<usize>();
        let map_buckets = (path_index.capacity() * 8 / 7).max(path_index.capacity());
        let map_bytes = map_buckets * (size_of::<(String, usize)>() + 1)
            + path_index.keys().map(String::capacity).sum::<usize>();
        size_of::<Self>() + entries_bytes + map_bytes
    }

    /// Estimated memory taken by this decoded archive, in bytes, for size-bounded caching.
    pub fn memory_size(&self) -> usize {
        self.memory_size
    }

    pub fn build_from_tar(tar_data_addr: &XorName, data: Bytes) -> Self {
        let mut entries = Vec::new();
        match String::from_utf8(data.to_vec()) {
            Ok(tar_index) => {
                let mut entry_counter = 1;
                for entry in tar_index.split('\n') {
                    if entry.is_empty() {
                        continue;
                    }
                    let parts = entry.split(' ').collect::<Vec<&str>>();
                    debug!("parts: [{:?}]", parts);
                    if parts.len() < 3 {
                        continue;
                    }

                    let path_string = Self::sanitise_path(parts[0]);
                    let offset = parts[1].parse::<u64>().unwrap_or(0);
                    let size = parts[2].parse::<u64>().unwrap_or(0);
                    let xorname_hex = parts.get(3);
                    let signature = parts.get(4);
                    let signer_document = parts.get(5);

                    let content_address = xorname_hex.and_then(|hex| XorName::from_hex(hex).ok());

                    let data_address_offset = DataAddressOffset {
                        data_address: *tar_data_addr,
                        content_address,
                        path: path_string,
                        offset,
                        size,
                        modified: entry_counter, // note: use a counter to derive date sequence by archive file order, as times are only embedded in the tar file itself
                        signature: signature.map(|s| ArchiveSignature::from_index(s)),
                        signer_document: signer_document.map(|s| s.to_string()),
                    };
                    debug!("insert into archive: path_string [{}], data address offset: [{:?}]", data_address_offset.path, data_address_offset);
                    entries.push(data_address_offset);
                    entry_counter += 1;
                }
            },
            Err(err) => {
                error!("Failed to parse public data for tar index [{}]", err);
            }
        }
        debug!("data_address_offsets size [{}]", entries.len());
        Archive::new(entries)
    }

    pub fn sanitise_path(path: &str) -> String {
        path.replace("\\", "/")
            .trim_start_matches("./")
            .trim_start_matches("/")
            .to_string()
    }

    /// Generates the archive.tar.idx content for the given tar file.
    /// Each line is "path offset size xorname signature document", for each file in the tar.
    ///
    /// The first files are those copied from an existing archive, whose signatures are `kept`. The
    /// rest are signed by `signer`, or not signed if there is none.
    pub fn index<R: Read + Seek>(reader: &mut R, signer: Option<&FileSigner>, kept: &[KeptSignature]) -> Result<String, std::io::Error> {
        let mut tar_archive = tar::Archive::new(reader);
        let mut index = String::new();
        let mut kept = kept.iter();

        let entries = tar_archive.entries()?;
        for entry_result in entries {
            let mut entry = entry_result?;
            let header = entry.header();

            // We only index files
            if header.entry_type().is_file() {
                let path = entry.path()?.to_path_buf();
                let path_str = path.to_str().unwrap_or("").to_string();
                let offset = entry.raw_file_position();
                let size = header.size()?;

                let mut content = Vec::new();
                entry.read_to_end(&mut content)?;
                let xor_name = xor_name::XorName::from_content(&content).0;
                let signed = match (kept.next(), signer) {
                    (Some(kept), _) => kept.index_fields(&xor_name),
                    (None, Some(signer)) => signer.sign(&xor_name),
                    (None, None) => hex::encode(xor_name),
                };

                index.push_str(&format!("{} {} {} {}\n", path_str, offset, size, signed));
            }
        }

        Ok(index)
    }

    /// The signature of the file at `offset` of the tar, for when it is copied to another archive.
    pub fn kept_signature(files_by_offset: &HashMap<u64, &DataAddressOffset>, path: &str, offset: u64, size: u64) -> KeptSignature {
        files_by_offset.get(&offset)
            .filter(|file| file.size == size && file.path == Self::sanitise_path(path))
            .map(|file| KeptSignature::of(file))
            .unwrap_or_default()
    }

    pub fn find_file(&self, search_key: &str) -> Option<&DataAddressOffset> {
        let search_key = if !search_key.contains('\\') && !search_key.starts_with("./") && !search_key.starts_with('/') {
            Cow::Borrowed(search_key)
        } else {
            Cow::Owned(Archive::sanitise_path(search_key))
        };
        self.path_index.get(search_key.as_ref()).map(|&index| &self.entries[index])
    }

    pub fn list_dir(&self, search_key: String) -> Vec<PathDetail> {
        debug!("list_dir - search_key: {}", &search_key);
        let search_key = Archive::sanitise_path(&search_key);
        let search_key_sanitised = if search_key.len() > 0 && search_key[search_key.len()-1..].to_string() != "/" {
            &format!("{}/", &search_key)
        } else {
            &search_key
        };

        let search_key_parts = search_key_sanitised.split("/").collect::<Vec<&str>>();
        debug!("list_dir - search_key_sanitised: {}", &search_key_sanitised);
        let mut vec = vec![];
        let mut map = HashMap::new();

        for data_address_offset in &self.entries {
            let path_parts = &data_address_offset.path.split("/").collect::<Vec<&str>>();

            debug!("search_key_parts.len(): {}, path_parts.len(): {}", search_key_parts.len(), path_parts.len());
            let mut i = 0;
            while i < search_key_parts.len() {
                if i > path_parts.len() - 1 {
                    break;
                }
                debug!("search_key_parts[i]: {}, path_parts[i]: {}, path: {}", search_key_parts[i], path_parts[i], data_address_offset.path);
                if search_key_parts[i] != "" && search_key_parts[i] != path_parts[i] {
                    break;
                }
                // todo: tar index don't include trailing slash, which makes it hard to derive if directory. Use zero file size for now.
                if i == path_parts.len() - 1 && data_address_offset.size != 0 {
                    debug!("adding file: {}", path_parts[i]);
                    let path_detail =  PathDetail {
                        path: data_address_offset.path.clone(),
                        display: path_parts[i].to_string(),
                        modified: data_address_offset.modified,
                        size: data_address_offset.size,
                        path_type: PathDetailType::FILE,
                    };
                    vec.push(path_detail);
                } else if i == search_key_parts.len() - 1 && !map.contains_key(&path_parts[i].to_string()) {
                    let dir_display = format!("{}/", path_parts[i]);
                    let mut dir_path = path_parts[..=i].join("/");
                    if !dir_path.ends_with('/') {
                        dir_path.push('/');
                    }

                    debug!("adding dir: {}", path_parts[i]);
                    let path_detail =  PathDetail {
                        path: dir_path,
                        display: dir_display,
                        modified: data_address_offset.modified,
                        size: 0,
                        path_type: PathDetailType::DIRECTORY,
                    };
                    vec.push(path_detail.clone());
                    map.insert(path_parts[i].to_string(), path_detail);
                } else if search_key_parts.len() > 1 && !map.contains_key(&"../".to_string()) {
                    let dir = "../".to_string();
                    let path_detail =  PathDetail {
                        path: dir.clone(),
                        display: dir.clone(),
                        modified: data_address_offset.modified,
                        size: 0,
                        path_type: PathDetailType::DIRECTORY,
                    };
                    vec.push(path_detail.clone());
                    map.insert("../".to_string(), path_detail);
                }
                i += 1;
            }
        }
        vec
    }

    pub fn vec(&self) -> &[DataAddressOffset] {
        &self.entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tar::Builder;

    fn create_test_data_address() -> XorName {
        XorName::default()
    }

    #[test]
    fn test_sanitise_path() {
        assert_eq!(Archive::sanitise_path("folder\\file.txt"), "folder/file.txt");
        assert_eq!(Archive::sanitise_path("./file.txt"), "file.txt");
        assert_eq!(Archive::sanitise_path("/file.txt"), "file.txt");
        assert_eq!(Archive::sanitise_path("file.txt"), "file.txt");
    }

    #[test]
    fn test_build_from_tar() {
        let tar_content = "file1.txt 100 50\nfolder/file2.txt 200 60\n";
        let data = Bytes::from(tar_content);
        let addr = create_test_data_address();

        let archive = Archive::build_from_tar(&addr, data);

        assert_eq!(archive.vec().len(), 2);
        assert!(archive.find_file("file1.txt").is_some());
        assert!(archive.find_file("folder/file2.txt").is_some());

        let file1 = archive.find_file("file1.txt").unwrap();
        assert_eq!(file1.offset, 100);
        assert_eq!(file1.size, 50);
        assert_eq!(file1.data_address, addr);
        assert_eq!(file1.content_address, None);
    }

    #[test]
    fn test_build_from_tar_with_content_address_reads_from_tar() {
        let content_address_hex = "98a070b3e8cb491a52547084ee2b935a219df84101de9a0f8b69fafba293ff7c";
        let tar_content = format!("file1.txt 100 50 {} abcdef\n", content_address_hex);
        let addr = create_test_data_address();

        let archive = Archive::build_from_tar(&addr, Bytes::from(tar_content));

        let file1 = archive.find_file("file1.txt").unwrap();
        // the file is read from within the tar, not from its content address
        assert_eq!(file1.data_address, addr);
        assert_eq!(file1.content_address, Some(XorName::from_hex(content_address_hex).unwrap()));
        assert_eq!(file1.signature, Some(ArchiveSignature::Bytes(vec![0xab, 0xcd, 0xef].into_boxed_slice())));
        assert_eq!(file1.signature_hex(), Some("abcdef".to_string()));
    }

    #[test]
    fn test_signature_bytes_and_non_hex_roundtrip_through_rmp_serde() {
        let content_address_hex = "98a070b3e8cb491a52547084ee2b935a219df84101de9a0f8b69fafba293ff7c";
        let real_len_hex = "cd".repeat(3309);
        let index = format!(
            "hex.txt 100 10 {content_address_hex} {real_len_hex} {content_address_hex}\n\
             upper.txt 200 10 {content_address_hex} ABCDEF\n\
             nonhex.txt 300 10 {content_address_hex} not-hex!\n"
        );
        let archive = Archive::build_from_tar(&create_test_data_address(), Bytes::from(index));
        let encoded = rmp_serde::to_vec(&archive).unwrap();
        // raw binary signature is ~3.3 KB, not ~6.6 KB hex or doubled
        assert!(encoded.len() < 4_500, "encoded archive unexpectedly large: {} bytes", encoded.len());

        let decoded: Archive = rmp_serde::from_slice(&encoded).unwrap();
        assert_eq!(decoded.find_file("hex.txt").unwrap().signature_hex().as_deref(), Some(real_len_hex.as_str()));
        assert_eq!(decoded.find_file("upper.txt").unwrap().signature_hex().as_deref(), Some("ABCDEF"));
        assert_eq!(decoded.find_file("nonhex.txt").unwrap().signature_hex().as_deref(), Some("not-hex!"));
        assert_eq!(decoded.memory_size(), archive.memory_size());
        assert!(decoded.memory_size() >= 3309 && decoded.memory_size() < 6000, "memory_size={}", decoded.memory_size());
    }

    #[test]
    fn test_find_file() {
        let tar_content = "file1.txt 100 50\n";
        let data = Bytes::from(tar_content);
        let addr = create_test_data_address();
        let archive = Archive::build_from_tar(&addr, data);

        assert!(archive.find_file("file1.txt").is_some());
        assert!(archive.find_file("/file1.txt").is_some());
        assert!(archive.find_file("./file1.txt").is_some());
        assert!(archive.find_file("nonexistent.txt").is_none());
    }

    #[test]
    fn test_list_dir_root() {
        let tar_content = "file1.txt 100 50\nfolder/file2.txt 200 60\n";
        let data = Bytes::from(tar_content);
        let addr = create_test_data_address();
        let archive = Archive::build_from_tar(&addr, data);

        let list = archive.list_dir("".to_string());
        assert_eq!(list.len(), 2); // file1.txt and folder/

        let has_file1 = list.iter().any(|p| p.path == "file1.txt" && p.display == "file1.txt" && p.path_type == PathDetailType::FILE);
        let has_folder = list.iter().any(|p| p.path == "folder/" && p.display == "folder/" && p.path_type == PathDetailType::DIRECTORY);

        assert!(has_file1);
        assert!(has_folder);
    }

    #[test]
    fn test_list_dir_sub() {
        let tar_content = "folder/file2.txt 200 60\nfolder/sub/file3.txt 300 70\n";
        let data = Bytes::from(tar_content);
        let addr = create_test_data_address();
        let archive = Archive::build_from_tar(&addr, data);

        let list = archive.list_dir("folder".to_string());
        // Should contain folder/file2.txt, folder/sub/, and ../
        assert_eq!(list.len(), 3);

        let has_file2 = list.iter().any(|p| p.path == "folder/file2.txt" && p.display == "file2.txt");
        let has_sub = list.iter().any(|p| p.path == "folder/sub/" && p.display == "sub/");
        let has_parent = list.iter().any(|p| p.path == "../");

        assert!(has_file2, "file2.txt missing or incorrect: {:?}", list);
        assert!(has_sub, "sub/ missing or incorrect: {:?}", list);
        assert!(has_parent, "../ missing or incorrect: {:?}", list);
    }

    #[test]
    fn test_list_dir_leading_slash() {
        let tar_content = "folder/file2.txt 200 60\n";
        let data = Bytes::from(tar_content);
        let addr = create_test_data_address();
        let archive = Archive::build_from_tar(&addr, data);

        // list_dir with leading slash should return same as without
        let list1 = archive.list_dir("folder".to_string());
        let list2 = archive.list_dir("/folder".to_string());

        assert_eq!(list1.len(), list2.len());
        assert_eq!(list1[0].path, list2[0].path);
    }

    #[test]
    fn test_index() {
        let mut buf = Vec::new();
        let dsa = ml_dsa_65();
        let (_, app_private_key) = dsa.generate_keypair().unwrap();

        {
            let mut builder = Builder::new(&mut buf);

            let data1 = b"hello world";
            let mut header1 = tar::Header::new_gnu();
            header1.set_size(data1.len() as u64);
            header1.set_path("file1.txt").unwrap();
            header1.set_cksum();
            builder.append(&header1, &data1[..]).unwrap();

            let data2 = b"anttp archive support";
            let mut header2 = tar::Header::new_gnu();
            header2.set_size(data2.len() as u64);
            header2.set_path("dir/file2.txt").unwrap();
            header2.set_cksum();
            builder.append(&header2, &data2[..]).unwrap();

            builder.finish().unwrap();
        }

        //let mut buf2 = Vec::new();
        let mut cursor = Cursor::new(&mut buf);
        let index = Archive::index(&mut cursor, Some(&FileSigner { secret_key: app_private_key, document: None }), &[]).unwrap();

        let lines: Vec<&str> = index.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("file1.txt "));
        assert!(lines[1].starts_with("dir/file2.txt "));

        // Verify offset and size
        let parts1: Vec<&str> = lines[0].split_whitespace().collect();
        assert_eq!(parts1[2], "11");
        assert_eq!(parts1[3], hex::encode(xor_name::XorName::from_content(b"hello world").0));
        assert_eq!(parts1[4].len(), 6618); // 6618 bytes as hex

        let parts2: Vec<&str> = lines[1].split_whitespace().collect();
        assert_eq!(parts2[2], "21");
        assert_eq!(parts2[3], hex::encode(xor_name::XorName::from_content(b"anttp archive support").0));
        assert_eq!(parts2[4].len(), 6618);
    }
}
