//! Publishing a Space's avatar and banner (XEP-0503 0.3.0). The host uploads
//! the image through an XEP-0363 slot first and passes what it uploaded.

use waddle_xmpp_client::space_images::{
    build_space_image_publish_iq, build_space_image_retract_iq, SpaceImageInfo, SpaceImageKind,
};

use crate::error::client_error_to_waddle;
use crate::{WaddleClient, WaddleError};

/// Which of a Space's two images.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaddleSpaceImageKind {
    Avatar,
    Banner,
}

impl From<WaddleSpaceImageKind> for SpaceImageKind {
    fn from(kind: WaddleSpaceImageKind) -> Self {
        match kind {
            WaddleSpaceImageKind::Avatar => Self::Avatar,
            WaddleSpaceImageKind::Banner => Self::Banner,
        }
    }
}

/// An uploaded image to publish as a Space's avatar or banner.
#[derive(uniffi::Record, Clone, Debug)]
pub struct WaddleSpaceImage {
    pub url: String,
    pub content_type: String,
    pub bytes: u32,
    /// Hex SHA-1 of the image.
    pub id: String,
}

#[uniffi::export(async_runtime = "tokio")]
impl WaddleClient {
    /// Publish `image` as the avatar or banner of the Space `node` on the
    /// spaces service `service`. Only the Space's owner may; the server
    /// refuses anyone else and refuses a URL it does not accept.
    pub async fn publish_space_image(
        &self,
        service: String,
        node: String,
        kind: WaddleSpaceImageKind,
        image: WaddleSpaceImage,
    ) -> Result<(), WaddleError> {
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        let info = SpaceImageInfo {
            url: image.url,
            content_type: image.content_type,
            bytes: image.bytes,
            id: image.id,
        };
        let iq = build_space_image_publish_iq(
            &format!("space-image-{}", uuid_like()),
            &service,
            &node,
            kind.into(),
            &info,
        );
        handle
            .send_iq(iq)
            .await
            .map(|_| ())
            .map_err(|error| client_error_to_waddle(&error))
    }

    /// Remove the avatar or banner of the Space `node` on `service`.
    pub async fn retract_space_image(
        &self,
        service: String,
        node: String,
        kind: WaddleSpaceImageKind,
    ) -> Result<(), WaddleError> {
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        let iq = build_space_image_retract_iq(
            &format!("space-image-{}", uuid_like()),
            &service,
            &node,
            kind.into(),
        );
        handle
            .send_iq(iq)
            .await
            .map(|_| ())
            .map_err(|error| client_error_to_waddle(&error))
    }
}

fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed).to_string()
}
