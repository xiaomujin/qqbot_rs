use thiserror::Error;

impl From<reqwest::Error> for MediaError {
    fn from(err: reqwest::Error) -> Self {
        // 分片 PUT 的 URL 带签名，错误链和 Debug 中也不能保留它。
        Self::Http(err.without_url())
    }
}

impl MediaError {
    /// 透传底层 API 错误码的排查建议。
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            MediaError::Api(e) => e.hint(),
            _ => None,
        }
    }
}

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("API 错误: {0}")]
    Api(#[from] qqbot_api::ApiError),

    #[error("分片上传失败: {}", qqbot_api::error::transport_reason(.0))]
    Http(#[source] reqwest::Error),

    #[error("分片 {index} 上传失败: HTTP {status}")]
    PartFailed { index: u32, status: u16 },

    #[error("预上传/上传响应缺少字段: {0}")]
    MissingField(String),

    #[error("文件为空")]
    Empty,

    #[error("分片规划与文件长度不一致（total={total}, planned={planned}）")]
    PartMismatch { total: usize, planned: usize },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn signed_put_failure_hides_the_address_and_signature() {
        let raw = reqwest::Client::new()
            .put("mock://objects.invalid/file?signature=fake_signature")
            .send().await.unwrap_err();
        assert!(raw.url().is_some());
        let err = MediaError::from(raw);
        assert!(matches!(&err, MediaError::Http(e) if e.url().is_none()));
        assert!(err.to_string().contains("请求构造失败"));
        for text in [format!("卡片生成失败：{err}"), format!("{err:?}")] {
            assert!(!text.contains("objects.invalid") && !text.contains("fake_signature"));
        }
    }
}
