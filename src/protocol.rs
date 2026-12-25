//! Minimal wire schema for the single-file and album RPCs in upstream `.proto`.
use prost::Message;

#[derive(Clone, Message)]
pub struct Empty {}

#[derive(Clone, Message)]
pub struct HashCheck {
    #[prost(message, optional, tag = "1")]
    pub query: Option<HashQuery>,
}
#[derive(Clone, Message)]
pub struct HashQuery {
    #[prost(message, optional, tag = "1")]
    pub hash: Option<HashValue>,
    #[prost(message, optional, tag = "2")]
    pub options: Option<Empty>,
}
#[derive(Clone, Message)]
pub struct HashValue {
    #[prost(bytes, tag = "1")]
    pub sha1: Vec<u8>,
}
#[derive(Clone, Message)]
pub struct Matches {
    #[prost(message, optional, tag = "1")]
    pub response: Option<MatchResponse>,
}
#[derive(Clone, Message)]
pub struct MatchResponse {
    #[prost(message, optional, tag = "2")]
    pub matched: Option<Matched>,
}
#[derive(Clone, Message)]
pub struct Matched {
    #[prost(message, optional, tag = "2")]
    pub item: Option<MediaKey>,
}
#[derive(Clone, Message)]
pub struct MediaKey {
    #[prost(string, tag = "1")]
    pub key: String,
}

#[derive(Clone, Message)]
pub struct UploadTokenRequest {
    #[prost(int32, tag = "1")]
    pub field1: i32,
    #[prost(int32, tag = "2")]
    pub field2: i32,
    #[prost(int32, tag = "3")]
    pub field3: i32,
    #[prost(int32, tag = "4")]
    pub field4: i32,
    #[prost(int64, tag = "7")]
    pub size: i64,
}
#[derive(Clone, Message)]
pub struct FinalizeToken {
    #[prost(int64, tag = "1")]
    pub version: i64,
    #[prost(bytes, tag = "2")]
    pub token: Vec<u8>,
}
#[derive(Clone, Message)]
pub struct Commit {
    #[prost(message, optional, tag = "1")]
    pub item: Option<CommitItem>,
    #[prost(message, optional, tag = "2")]
    pub device: Option<Device>,
    #[prost(bytes, tag = "3")]
    pub field_mask: Vec<u8>,
}
#[derive(Clone, Message)]
pub struct CommitItem {
    #[prost(message, optional, tag = "1")]
    pub token: Option<FinalizeToken>,
    #[prost(string, tag = "2")]
    pub filename: String,
    #[prost(bytes, tag = "3")]
    pub sha1: Vec<u8>,
    #[prost(message, optional, tag = "4")]
    pub timestamp: Option<Timestamp>,
    #[prost(int64, tag = "7")]
    pub quality: i64,
    #[prost(int64, tag = "10")]
    pub field10: i64,
}
#[derive(Clone, Message)]
pub struct Timestamp {
    #[prost(int64, tag = "1")]
    pub seconds: i64,
    #[prost(int64, tag = "2")]
    pub field2: i64,
}
#[derive(Clone, Message)]
pub struct Device {
    #[prost(string, tag = "3")]
    pub model: String,
    #[prost(string, tag = "4")]
    pub make: String,
    #[prost(int64, tag = "5")]
    pub api_version: i64,
}
#[derive(Clone, Message)]
pub struct CommitResponse {
    #[prost(message, repeated, tag = "1")]
    pub items: Vec<CommitResult>,
}
#[derive(Clone, Message)]
pub struct CommitResult {
    #[prost(message, optional, tag = "3")]
    pub item: Option<MediaKey>,
}

#[derive(Clone, Message)]
pub struct CreateAlbum {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(int64, tag = "2")]
    pub timestamp: i64,
    #[prost(int64, tag = "3")]
    pub field3: i64,
    #[prost(message, repeated, tag = "4")]
    pub items: Vec<AlbumItem>,
    #[prost(message, optional, tag = "6")]
    pub field6: Option<Empty>,
    #[prost(message, optional, tag = "7")]
    pub action: Option<AlbumAction>,
    #[prost(message, optional, tag = "8")]
    pub device: Option<Device>,
}
#[derive(Clone, Message)]
pub struct AlbumItem {
    #[prost(message, optional, tag = "1")]
    pub item: Option<MediaKey>,
}
#[derive(Clone, Message)]
pub struct AlbumAction {
    #[prost(int64, tag = "1")]
    pub value: i64,
}
#[derive(Clone, Message)]
pub struct AlbumResponse {
    #[prost(message, optional, tag = "1")]
    pub album: Option<MediaKey>,
}
#[derive(Clone, Message)]
pub struct AddToAlbum {
    #[prost(string, repeated, tag = "1")]
    pub items: Vec<String>,
    #[prost(string, tag = "2")]
    pub album: String,
    #[prost(message, optional, tag = "5")]
    pub action: Option<AlbumAction>,
    #[prost(message, optional, tag = "6")]
    pub device: Option<Device>,
    #[prost(int64, tag = "7")]
    pub timestamp: i64,
}
