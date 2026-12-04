use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tty7_proto::v1::{UploadRequest, UploadStart, UploadStarted, upload_request};

pub struct Upload {
    pub path: String,
    input: mpsc::Sender<UploadRequest>,
    events: tonic::Streaming<UploadStarted>,
}

impl Upload {
    pub async fn send_path(mut self, source: &std::path::Path) -> std::io::Result<String> {
        use tokio::io::AsyncReadExt;

        let mut paths = vec![(source.to_path_buf(), Vec::<String>::new())];
        let mut buffer = vec![0; 256 * 1024];
        while let Some((path, relative)) = paths.pop() {
            let metadata = tokio::fs::metadata(&path).await?;
            if !relative.is_empty() {
                self.send(UploadRequest {
                    request: Some(upload_request::Request::Entry(
                        tty7_proto::v1::UploadEntry {
                            path: relative.clone(),
                            size: (!metadata.is_dir()).then_some(metadata.len()),
                        },
                    )),
                })
                .await
                .map_err(std::io::Error::other)?;
            }
            if metadata.is_dir() {
                let mut entries = tokio::fs::read_dir(path).await?;
                while let Some(entry) = entries.next_entry().await? {
                    if entry.file_type().await?.is_symlink() {
                        continue;
                    }
                    let mut relative = relative.clone();
                    relative.push(entry.file_name().into_string().map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "file name is not UTF-8",
                        )
                    })?);
                    paths.push((entry.path(), relative));
                }
            } else {
                let mut file = tokio::fs::File::open(path).await?;
                loop {
                    let count = file.read(&mut buffer).await?;
                    if count == 0 {
                        break;
                    }
                    self.write(buffer[..count].to_vec())
                        .await
                        .map_err(std::io::Error::other)?;
                }
            }
        }
        self.finish().await.map_err(std::io::Error::other)
    }

    pub async fn start(
        client: &mut crate::Client,
        start: UploadStart,
    ) -> Result<Self, tonic::Status> {
        let (input, receiver) = mpsc::channel(32);
        input
            .send(UploadRequest {
                request: Some(upload_request::Request::Start(start)),
            })
            .await
            .unwrap();
        let mut events = client
            .rpc
            .upload(ReceiverStream::new(receiver))
            .await?
            .into_inner();
        let first = events
            .message()
            .await?
            .ok_or_else(|| tonic::Status::unavailable("upload ended before starting"))?;
        Ok(Self {
            path: first.path.unwrap(),
            input,
            events,
        })
    }

    pub async fn finish(self) -> Result<String, tonic::Status> {
        let Self {
            path,
            input,
            mut events,
        } = self;
        drop(input);
        while events.message().await?.is_some() {}
        Ok(path)
    }

    pub async fn write(&mut self, bytes: Vec<u8>) -> Result<(), tonic::Status> {
        self.send(UploadRequest {
            request: Some(upload_request::Request::Chunk(bytes)),
        })
        .await
    }

    async fn send(&mut self, request: UploadRequest) -> Result<(), tonic::Status> {
        tokio::select! {
            result = self.input.send(request) => result.map_err(|_| tonic::Status::unavailable("upload closed")),
            event = self.events.message() => {
                event?;
                Err(tonic::Status::unavailable("upload ended before completion"))
            }
        }
    }
}
