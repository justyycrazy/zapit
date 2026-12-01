use std::collections::HashSet;
use std::fmt;

use media_core::SourceConfig;
use media_core::config::TransportMode;
use serde::{Deserialize, Serialize};

use crate::playback::SourceSpec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelIndex {
    pub group: usize,
    pub channel: usize,
}

impl ChannelIndex {
    pub const fn new(group: usize, channel: usize) -> Self {
        Self { group, channel }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceTransport {
    #[default]
    Auto,
    Tcp,
    Udp,
}

impl From<SourceTransport> for TransportMode {
    fn from(value: SourceTransport) -> Self {
        match value {
            SourceTransport::Auto => Self::Auto,
            SourceTransport::Tcp => Self::Tcp,
            SourceTransport::Udp => Self::Udp,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelCatalog {
    groups: Vec<ChannelGroup>,
}

impl fmt::Debug for ChannelCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelCatalog")
            .field("groups", &self.groups.len())
            .field("channels", &self.channel_count())
            .finish()
    }
}

impl ChannelCatalog {
    pub fn empty() -> Self {
        Self { groups: Vec::new() }
    }

    pub fn from_json(input: &str) -> Result<Self, CatalogError> {
        let imported: ImportCatalog = serde_json::from_str(input).map_err(|e| {
            let kind = match e.classify() {
                serde_json::error::Category::Io => "读取失败",
                serde_json::error::Category::Syntax => "语法错误",
                serde_json::error::Category::Data => "字段类型或结构不匹配",
                serde_json::error::Category::Eof => "文件不完整",
            };
            CatalogError::new(format!(
                "JSON {kind}（第 {} 行，第 {} 列）",
                e.line(),
                e.column()
            ))
        })?;
        if imported.version != 1 {
            return Err(CatalogError::at(
                "version",
                format!("不支持的版本 {}，当前仅支持 1", imported.version),
            ));
        }

        let groups = imported
            .groups
            .into_iter()
            .enumerate()
            .map(|(group_index, group)| {
                let path = format!("groups[{group_index}]");
                let name = normalized_name(&path, "频道组", group.name)?;
                let channels = group
                    .channels
                    .into_iter()
                    .enumerate()
                    .map(|(channel_index, channel)| convert_channel(&path, channel_index, channel))
                    .collect::<Result<Vec<_>, _>>()?;
                reject_duplicate_names(
                    &path,
                    "频道",
                    channels.iter().map(|channel| channel.name.as_str()),
                )?;
                Ok(ChannelGroup { name, channels })
            })
            .collect::<Result<Vec<_>, _>>()?;
        reject_duplicate_names(
            "groups",
            "频道组",
            groups.iter().map(|group| group.name.as_str()),
        )?;

        let catalog = Self { groups };
        catalog.validate()?;
        Ok(catalog)
    }

    pub fn replace_from_json(&mut self, input: &str) -> Result<(), CatalogError> {
        let replacement = Self::from_json(input)?;
        *self = replacement;
        Ok(())
    }

    pub fn validate(&self) -> Result<(), CatalogError> {
        reject_duplicate_names(
            "groups",
            "频道组",
            self.groups.iter().map(|group| group.name.as_str()),
        )?;
        for (group_index, group) in self.groups.iter().enumerate() {
            let group_path = format!("groups[{group_index}]");
            validate_name(&group_path, "频道组", &group.name)?;
            reject_duplicate_names(
                &group_path,
                "频道",
                group.channels.iter().map(|channel| channel.name.as_str()),
            )?;
            for (channel_index, channel) in group.channels.iter().enumerate() {
                let channel_path = format!("{group_path}.channels[{channel_index}]");
                validate_name(&channel_path, "频道", &channel.name)?;
                if channel.sources.is_empty() {
                    return Err(CatalogError::at(
                        format!("{channel_path}.sources"),
                        "每个频道至少需要一个源",
                    ));
                }
                if channel.selected_source >= channel.sources.len() {
                    return Err(CatalogError::at(
                        format!("{channel_path}.selected_source"),
                        "保存的源选择已超出范围",
                    ));
                }
                reject_duplicate_names(
                    &channel_path,
                    "源",
                    channel.sources.iter().map(|source| source.name.as_str()),
                )?;
                for (source_index, source) in channel.sources.iter().enumerate() {
                    let source_path = format!("{channel_path}.sources[{source_index}]");
                    validate_source(&source_path, source)?;
                }
            }
        }
        Ok(())
    }

    pub fn groups(&self) -> &[ChannelGroup] {
        &self.groups
    }

    pub fn channel_count(&self) -> usize {
        self.groups.iter().map(|group| group.channels.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.channel_count() == 0
    }

    pub fn channel(&self, index: ChannelIndex) -> Option<&Channel> {
        self.groups
            .get(index.group)
            .and_then(|group| group.channels.get(index.channel))
    }

    pub fn channel_number(&self, index: ChannelIndex) -> Option<u32> {
        let mut number = 1;
        for (group_index, group) in self.groups.iter().enumerate() {
            if group_index == index.group {
                return (index.channel < group.channels.len())
                    .then_some(number + index.channel as u32);
            }
            number += group.channels.len() as u32;
        }
        None
    }

    fn channel_mut(&mut self, index: ChannelIndex) -> Option<&mut Channel> {
        self.groups
            .get_mut(index.group)
            .and_then(|group| group.channels.get_mut(index.channel))
    }

    pub fn selected_spec(&self, index: ChannelIndex) -> Option<SourceSpec> {
        let channel = self.channel(index)?;
        Some(channel.sources.get(channel.selected_source)?.to_spec())
    }

    pub fn select_source(
        &mut self,
        index: ChannelIndex,
        source_index: usize,
    ) -> Result<SourceSpec, CatalogError> {
        let channel = self.channel_mut(index).ok_or_else(|| {
            CatalogError::at(
                format!("groups[{}].channels[{}]", index.group, index.channel),
                "频道不存在",
            )
        })?;
        let source = channel.sources.get(source_index).ok_or_else(|| {
            CatalogError::at(
                format!(
                    "groups[{}].channels[{}].sources[{source_index}]",
                    index.group, index.channel
                ),
                "源不存在",
            )
        })?;
        let spec = source.to_spec();
        channel.selected_source = source_index;
        Ok(spec)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelGroup {
    name: String,
    channels: Vec<Channel>,
}

impl ChannelGroup {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn channels(&self) -> &[Channel] {
        &self.channels
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Channel {
    name: String,
    sources: Vec<ChannelSource>,
    #[serde(default)]
    selected_source: usize,
}

impl Channel {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn sources(&self) -> &[ChannelSource] {
        &self.sources
    }

    pub fn selected_source(&self) -> usize {
        self.selected_source
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelSource {
    name: String,
    url: String,
    #[serde(default)]
    transport: SourceTransport,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

impl ChannelSource {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn protocol(&self) -> &'static str {
        if self.url.starts_with("rtsp://") {
            "RTSP"
        } else {
            "RTP"
        }
    }

    fn to_spec(&self) -> SourceSpec {
        if self.url.starts_with("rtsp://") {
            SourceSpec::Rtsp {
                url: self.url.clone(),
                transport: self.transport.into(),
                credentials: self
                    .username
                    .as_ref()
                    .map(|username| (username.clone(), self.password.clone().unwrap_or_default())),
            }
        } else {
            SourceSpec::Rtp {
                url: self.url.clone(),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogError {
    message: String,
}

impl CatalogError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    fn at(path: impl AsRef<str>, message: impl fmt::Display) -> Self {
        Self::new(format!("{}：{message}", path.as_ref()))
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CatalogError {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportCatalog {
    version: u32,
    groups: Vec<ImportGroup>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportGroup {
    name: String,
    channels: Vec<ImportChannel>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportChannel {
    name: String,
    sources: Vec<ImportSource>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportSource {
    name: Option<String>,
    url: String,
    #[serde(default)]
    transport: SourceTransport,
    username: Option<String>,
    password: Option<String>,
}

fn convert_channel(
    group_path: &str,
    channel_index: usize,
    imported: ImportChannel,
) -> Result<Channel, CatalogError> {
    let path = format!("{group_path}.channels[{channel_index}]");
    let name = normalized_name(&path, "频道", imported.name)?;
    if imported.sources.is_empty() {
        return Err(CatalogError::at(
            format!("{path}.sources"),
            "每个频道至少需要一个源",
        ));
    }
    let sources = imported
        .sources
        .into_iter()
        .enumerate()
        .map(|(source_index, source)| {
            let source_path = format!("{path}.sources[{source_index}]");
            let name = match source.name {
                Some(name) => normalized_name(&source_path, "源", name)?,
                None => format!("源 {}", source_index + 1),
            };
            let url = source.url.trim().to_owned();
            if url.is_empty() {
                return Err(CatalogError::at(
                    format!("{source_path}.url"),
                    "源地址不能为空",
                ));
            }
            let converted = ChannelSource {
                name,
                url,
                transport: source.transport,
                username: source.username,
                password: source.password,
            };
            validate_source(&source_path, &converted)?;
            Ok(converted)
        })
        .collect::<Result<Vec<_>, _>>()?;
    reject_duplicate_names(
        &path,
        "源",
        sources.iter().map(|source| source.name.as_str()),
    )?;
    Ok(Channel {
        name,
        sources,
        selected_source: 0,
    })
}

fn validate_source(path: &str, source: &ChannelSource) -> Result<(), CatalogError> {
    validate_name(path, "源", &source.name)?;
    if source.url.is_empty() || source.url.trim() != source.url {
        return Err(CatalogError::at(
            format!("{path}.url"),
            "源地址不能为空且首尾不能包含空白",
        ));
    }
    let config = SourceConfig::from_url(&source.url).map_err(|_| {
        CatalogError::at(format!("{path}.url"), "仅支持有效的 rtp:// 或 rtsp:// 地址")
    })?;
    match config {
        SourceConfig::Rtp(_) => {
            if source.transport != SourceTransport::Auto {
                return Err(CatalogError::at(
                    format!("{path}.transport"),
                    "RTP 源不支持 transport 设置",
                ));
            }
            if source.username.is_some() || source.password.is_some() {
                return Err(CatalogError::at(path, "RTP 源不支持用户名或密码"));
            }
        }
        SourceConfig::Rtsp(_) => {
            let has_username = source
                .username
                .as_ref()
                .is_some_and(|username| !username.is_empty());
            if source.password.is_some() && !has_username {
                return Err(CatalogError::at(
                    format!("{path}.username"),
                    "填写密码时必须同时提供非空用户名",
                ));
            }
            if !has_username && source.username.is_some() {
                return Err(CatalogError::at(
                    format!("{path}.username"),
                    "用户名不能为空；不需要认证时请省略该字段",
                ));
            }
        }
    }
    Ok(())
}

fn normalized_name(path: &str, kind: &str, name: String) -> Result<String, CatalogError> {
    let name = name.trim().to_owned();
    validate_name(path, kind, &name)?;
    Ok(name)
}

fn validate_name(path: &str, kind: &str, name: &str) -> Result<(), CatalogError> {
    if name.is_empty() {
        Err(CatalogError::at(
            format!("{path}.name"),
            format!("{kind}名称不能为空"),
        ))
    } else {
        Ok(())
    }
}

fn reject_duplicate_names<'a>(
    path: &str,
    kind: &str,
    names: impl IntoIterator<Item = &'a str>,
) -> Result<(), CatalogError> {
    let mut seen = HashSet::new();
    for name in names {
        if !seen.insert(name) {
            return Err(CatalogError::at(path, format!("{kind}名称“{name}”重复")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"{
        "version": 1,
        "groups": [
            {
                "name": "央视频道",
                "channels": [
                    {
                        "name": "CCTV-1 综合",
                        "sources": [
                            { "name": "首选源", "url": "rtp://239.255.0.1:1025" },
                            {
                                "name": "备用源",
                                "url": "rtsp://192.0.2.10:554/live",
                                "transport": "tcp",
                                "username": "example-user",
                                "password": "example-password"
                            }
                        ]
                    },
                    {
                        "name": "CCTV-2 财经",
                        "sources": [
                            { "url": "rtp://239.255.0.2:1025" }
                        ]
                    }
                ]
            },
            {
                "name": "卫视频道",
                "channels": [
                    {
                        "name": "示例卫视",
                        "sources": [
                            { "url": "rtsp://192.0.2.20/live" }
                        ]
                    }
                ]
            }
        ]
    }"#;

    #[test]
    fn imports_groups_channels_sources_and_defaults() {
        let catalog = ChannelCatalog::from_json(VALID).expect("合法频道列表");
        assert_eq!(catalog.groups().len(), 2);
        assert_eq!(catalog.channel_count(), 3);
        let first = catalog.channel(ChannelIndex::new(0, 0)).unwrap();
        assert_eq!(first.name(), "CCTV-1 综合");
        assert_eq!(first.selected_source(), 0);
        assert_eq!(first.sources()[0].protocol(), "RTP");
        assert_eq!(first.sources()[1].protocol(), "RTSP");
        let second = catalog.channel(ChannelIndex::new(0, 1)).unwrap();
        assert_eq!(second.sources()[0].name(), "源 1");
        let SourceSpec::Rtp { url } = catalog.selected_spec(ChannelIndex::new(0, 1)).unwrap()
        else {
            panic!("默认源应为 RTP");
        };
        assert_eq!(url, "rtp://239.255.0.2:1025");
    }

    #[test]
    fn numbers_channels_sequentially_across_groups() {
        let catalog = ChannelCatalog::from_json(VALID).unwrap();
        assert_eq!(catalog.channel_number(ChannelIndex::new(0, 0)), Some(1));
        assert_eq!(catalog.channel_number(ChannelIndex::new(0, 1)), Some(2));
        assert_eq!(catalog.channel_number(ChannelIndex::new(1, 0)), Some(3));
        assert_eq!(catalog.channel_number(ChannelIndex::new(2, 0)), None);
        assert_eq!(catalog.channel_number(ChannelIndex::new(0, 99)), None);
    }

    #[test]
    fn remembers_selected_source_and_builds_rtsp_spec() {
        let mut catalog = ChannelCatalog::from_json(VALID).unwrap();
        let index = ChannelIndex::new(0, 0);
        let spec = catalog.select_source(index, 1).expect("选择备用源");
        assert_eq!(catalog.channel(index).unwrap().selected_source(), 1);
        let SourceSpec::Rtsp {
            url,
            transport,
            credentials,
        } = spec
        else {
            panic!("应为 RTSP 源");
        };
        assert_eq!(url, "rtsp://192.0.2.10:554/live");
        assert_eq!(transport, TransportMode::Tcp);
        assert_eq!(
            credentials,
            Some(("example-user".into(), "example-password".into()))
        );
        let persisted = catalog.selected_spec(index).unwrap();
        let SourceSpec::Rtsp { url, .. } = persisted else {
            panic!("应记住 RTSP 源");
        };
        assert_eq!(url, "rtsp://192.0.2.10:554/live");
    }

    #[test]
    fn trims_names_and_url() {
        let input = r#"{
            "version":1,
            "groups":[{
                "name":"  分组  ",
                "channels":[{
                    "name":"  频道  ",
                    "sources":[{"name":"  源  ","url":"  rtp://239.255.0.1:1025  "}]
                }]
            }]
        }"#;
        let catalog = ChannelCatalog::from_json(input).unwrap();
        assert_eq!(catalog.groups()[0].name(), "分组");
        let channel = catalog.channel(ChannelIndex::new(0, 0)).unwrap();
        assert_eq!(channel.name(), "频道");
        assert_eq!(channel.sources()[0].name(), "源");
        let SourceSpec::Rtp { url } = catalog.selected_spec(ChannelIndex::new(0, 0)).unwrap()
        else {
            panic!("应为 RTP");
        };
        assert_eq!(url, "rtp://239.255.0.1:1025");
    }

    #[test]
    fn rejects_malformed_json_without_replacing_existing_catalog() {
        let mut catalog = ChannelCatalog::from_json(VALID).unwrap();
        let error = catalog
            .replace_from_json(r#"{"version":1,"groups":["#)
            .unwrap_err();
        assert!(error.to_string().contains("JSON"));
        assert_eq!(catalog.channel_count(), 3);
    }

    #[test]
    fn rejects_unknown_version_and_fields() {
        let version = ChannelCatalog::from_json(r#"{"version":2,"groups":[]}"#).unwrap_err();
        assert!(version.to_string().contains("version"));
        let field = ChannelCatalog::from_json(r#"{"version":1,"groups":[],"unexpected":true}"#)
            .unwrap_err();
        assert!(field.to_string().contains("字段类型或结构不匹配"));
    }

    #[test]
    fn rejects_duplicate_names_at_each_level() {
        for input in [
            r#"{"version":1,"groups":[{"name":"A","channels":[]},{"name":"A","channels":[]}]}"#,
            r#"{"version":1,"groups":[{"name":"A","channels":[{"name":"B","sources":[{"url":"rtp://239.255.0.1:1025"}]},{"name":"B","sources":[{"url":"rtp://239.255.0.2:1025"}]}]}]}"#,
            r#"{"version":1,"groups":[{"name":"A","channels":[{"name":"B","sources":[{"name":"C","url":"rtp://239.255.0.1:1025"},{"name":"C","url":"rtp://239.255.0.2:1025"}]}]}]}"#,
        ] {
            assert!(
                ChannelCatalog::from_json(input)
                    .unwrap_err()
                    .to_string()
                    .contains("重复")
            );
        }
    }

    #[test]
    fn rejects_empty_names_and_sources() {
        let empty_name = r#"{"version":1,"groups":[{"name":" ","channels":[]}]}"#;
        assert!(
            ChannelCatalog::from_json(empty_name)
                .unwrap_err()
                .to_string()
                .contains("名称不能为空")
        );
        let no_sources =
            r#"{"version":1,"groups":[{"name":"A","channels":[{"name":"B","sources":[]}]}]}"#;
        assert!(
            ChannelCatalog::from_json(no_sources)
                .unwrap_err()
                .to_string()
                .contains("至少需要一个源")
        );
    }

    #[test]
    fn rejects_invalid_protocol_and_address_without_echoing_url() {
        for input in [
            r#"{"version":1,"groups":[{"name":"A","channels":[{"name":"B","sources":[{"url":"http://example.com/live?secret=value"}]}]}]}"#,
            r#"{"version":1,"groups":[{"name":"A","channels":[{"name":"B","sources":[{"url":"rtsp://?secret=value"}]}]}]}"#,
        ] {
            let error = ChannelCatalog::from_json(input).unwrap_err().to_string();
            assert!(error.contains("groups[0].channels[0].sources[0].url"));
            assert!(!error.contains("secret=value"));
        }
    }

    #[test]
    fn rejects_invalid_credentials_and_rtp_options() {
        let password_only = r#"{"version":1,"groups":[{"name":"A","channels":[{"name":"B","sources":[{"url":"rtsp://192.0.2.10/live","password":"secret"}]}]}]}"#;
        assert!(
            ChannelCatalog::from_json(password_only)
                .unwrap_err()
                .to_string()
                .contains("username")
        );
        let rtp_tcp = r#"{"version":1,"groups":[{"name":"A","channels":[{"name":"B","sources":[{"url":"rtp://239.255.0.1:1025","transport":"tcp"}]}]}]}"#;
        assert!(
            ChannelCatalog::from_json(rtp_tcp)
                .unwrap_err()
                .to_string()
                .contains("RTP 源不支持")
        );
    }

    #[test]
    fn rejects_out_of_range_persisted_source_selection() {
        let catalog = ChannelCatalog::from_json(VALID).unwrap();
        let mut value = serde_json::to_value(catalog).unwrap();
        value["groups"][0]["channels"][0]["selected_source"] = 99.into();
        let restored: ChannelCatalog = serde_json::from_value(value).unwrap();
        assert!(
            restored
                .validate()
                .unwrap_err()
                .to_string()
                .contains("超出范围")
        );
    }

    #[test]
    fn serialized_roundtrip_preserves_selection() {
        let mut catalog = ChannelCatalog::from_json(VALID).unwrap();
        catalog.select_source(ChannelIndex::new(0, 0), 1).unwrap();
        let encoded = serde_json::to_string(&catalog).unwrap();
        let restored: ChannelCatalog = serde_json::from_str(&encoded).unwrap();
        restored.validate().unwrap();
        assert_eq!(
            restored
                .channel(ChannelIndex::new(0, 0))
                .unwrap()
                .selected_source(),
            1
        );
    }
}
