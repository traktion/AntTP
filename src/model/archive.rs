use std::collections::HashMap;
use std::io::{Read, Seek};
use ant_core::data::XorName;
use bytes::Bytes;
use hex::FromHex;
use log::{debug, error};
use saorsa_pqc::api::sig::MlDsaSecretKey;
use saorsa_pqc::ml_dsa_65;
use serde::{Deserialize, Serialize};
use crate::model::path_detail::{PathDetail, PathDetailType};

#[derive(Clone,Serialize,Deserialize)]
pub struct Archive {
    data_address_offsets_map: HashMap<String, DataAddressOffset>,
    data_address_offsets_vec: Vec<DataAddressOffset>,
}

#[derive(Clone,Debug,Serialize,Deserialize)]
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
    pub signature: Option<String>,
}

impl Archive {
    pub fn new(data_address_offsets_map: HashMap<String, DataAddressOffset>, data_address_offsets_vec: Vec<DataAddressOffset>) -> Self {
        Archive { data_address_offsets_map, data_address_offsets_vec }
    }

    pub fn build_from_tar(tar_data_addr: &XorName, data: Bytes) -> Self {
        let mut data_address_offsets_map = HashMap::new();
        let mut data_address_offsets_vec = Vec::new();
        match String::from_utf8(data.to_vec()) {
            Ok(tar_index) => {
                let mut entry_counter = 1;
                for entry in tar_index.split('\n') {
                    if entry.is_empty() {
                        continue;
                    }
                    let entry_str = entry.to_string();
                    let parts = entry_str.split(' ').collect::<Vec<&str>>();
                    debug!("parts: [{:?}]", parts);
                    if parts.len() < 3 {
                        continue;
                    }

                    let path_string = Self::sanitise_path(parts.get(0).expect("path missing from tar"));
                    let offset = parts.get(1).expect("offset missing from tar").parse::<u64>().unwrap_or_else(|_| 0);
                    let size = parts.get(2).expect("size missing from tar").parse::<u64>().unwrap_or_else(|_| 0);
                    let xorname_hex = parts.get(3);
                    let signature = parts.get(4);

                    let content_address = xorname_hex.and_then(|hex| XorName::from_hex(hex).ok());

                    let data_address_offset = DataAddressOffset {
                        data_address: *tar_data_addr,
                        content_address,
                        path: path_string.clone(),
                        offset,
                        size,
                        modified: entry_counter, // note: use a counter to derive date sequence by archive file order, as times are only embedded in the tar file itself
                        signature: signature.map(|s| s.to_string()),
                    };
                    debug!("insert into archive: path_string [{}], data address offset: [{:?}]", path_string, data_address_offset);
                    data_address_offsets_map.insert(
                        path_string.clone(),
                        data_address_offset.clone()
                    );
                    data_address_offsets_vec.push(data_address_offset);
                    entry_counter += 1;
                }
            },
            Err(err) => {
                error!("Failed to parse public data for tar index [{}]", err);
            }
        }
        debug!("data_address_offsets size [{}]", data_address_offsets_map.len());
        Archive::new(data_address_offsets_map, data_address_offsets_vec)
    }

    pub fn sanitise_path(path: &str) -> String {
        path.replace("\\", "/")
            .trim_start_matches("./")
            .trim_start_matches("/")
            .to_string()
    }

    /// Generates the archive.tar.idx content for the given tar file.
    /// Each line is "path offset size xorname signature", for each file in the tar.
    pub fn index<R: Read + Seek>(reader: &mut R, app_private_key: &MlDsaSecretKey) -> Result<String, std::io::Error> {
        let mut tar_archive = tar::Archive::new(reader);
        let mut index = String::new();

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
                let xor_name_hex = hex::encode(xor_name);
                let dsa = ml_dsa_65();
                let signature = dsa.sign(app_private_key, &xor_name).unwrap();
                let signature_hex = hex::encode(signature.to_bytes());

                index.push_str(&format!("{} {} {} {} {}\n", path_str, offset, size, xor_name_hex, signature_hex));
            }
        }

        Ok(index)
    }

    pub fn find_file(&self, search_key: &String) -> Option<&DataAddressOffset> {
        let search_key = Archive::sanitise_path(&search_key);
        self.data_address_offsets_map.get(&search_key)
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

        for data_address_offset in &self.data_address_offsets_vec {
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

    pub fn map(&self) -> &HashMap<String, DataAddressOffset> {
        &self.data_address_offsets_map
    }

    pub fn vec(&self) -> &Vec<DataAddressOffset> {
        &self.data_address_offsets_vec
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
        
        assert_eq!(archive.map().len(), 2);
        assert!(archive.find_file(&"file1.txt".to_string()).is_some());
        assert!(archive.find_file(&"folder/file2.txt".to_string()).is_some());
        
        let file1 = archive.find_file(&"file1.txt".to_string()).unwrap();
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

        let file1 = archive.find_file(&"file1.txt".to_string()).unwrap();
        // the file is read from within the tar, not from its content address
        assert_eq!(file1.data_address, addr);
        assert_eq!(file1.content_address, Some(XorName::from_hex(content_address_hex).unwrap()));
        assert_eq!(file1.signature, Some("abcdef".to_string()));
    }

    #[test]
    fn test_find_file() {
        let tar_content = "file1.txt 100 50\n";
        let data = Bytes::from(tar_content);
        let addr = create_test_data_address();
        let archive = Archive::build_from_tar(&addr, data);

        assert!(archive.find_file(&"file1.txt".to_string()).is_some());
        assert!(archive.find_file(&"nonexistent.txt".to_string()).is_none());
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
        let index = Archive::index(&mut cursor, &app_private_key).unwrap();
        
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
