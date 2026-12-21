// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! An in-process tonic server and client over a Unix socket: checks that the
//! generated `VfsObjects` and `VfsControl` services compile, that `Hello`
//! works end to end, and that unimplemented RPCs surface as `UNIMPLEMENTED`.

use std::pin::Pin;

use futures::Stream;
use hyper_util::rt::TokioIo;
use jjfsd_proto::PROTOCOL_VERSION;
use jjfsd_proto::check_compatible;
use jjfsd_proto::v1alpha::ControlFromDaemon;
use jjfsd_proto::v1alpha::ControlFromJjfsd;
use jjfsd_proto::v1alpha::HelloRequest;
use jjfsd_proto::v1alpha::HelloResponse;
use jjfsd_proto::v1alpha::ListWorkspacesRequest;
use jjfsd_proto::v1alpha::ListWorkspacesResponse;
use jjfsd_proto::v1alpha::ProtocolVersion;
use jjfsd_proto::v1alpha::ReadFileRequest;
use jjfsd_proto::v1alpha::ReadFileResponse;
use jjfsd_proto::v1alpha::ReadSymlinkRequest;
use jjfsd_proto::v1alpha::ReadSymlinkResponse;
use jjfsd_proto::v1alpha::ReadTreeRequest;
use jjfsd_proto::v1alpha::ReadTreeResponse;
use jjfsd_proto::v1alpha::StatFileRequest;
use jjfsd_proto::v1alpha::StatFileResponse;
use jjfsd_proto::v1alpha::WriteFileRequest;
use jjfsd_proto::v1alpha::WriteFileResponse;
use jjfsd_proto::v1alpha::WriteSymlinkRequest;
use jjfsd_proto::v1alpha::WriteSymlinkResponse;
use jjfsd_proto::v1alpha::vfs_control_client::VfsControlClient;
use jjfsd_proto::v1alpha::vfs_control_server::VfsControl;
use jjfsd_proto::v1alpha::vfs_control_server::VfsControlServer;
use jjfsd_proto::v1alpha::vfs_objects_client::VfsObjectsClient;
use jjfsd_proto::v1alpha::vfs_objects_server::VfsObjects;
use jjfsd_proto::v1alpha::vfs_objects_server::VfsObjectsServer;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::Code;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::Streaming;
use tonic::transport::Channel;
use tonic::transport::Endpoint;

type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// Answers `Hello` the way jj-daemon must: refuse a different major version.
struct HelloOnly;

#[tonic::async_trait]
impl VfsObjects for HelloOnly {
    async fn hello(
        &self,
        request: Request<HelloRequest>,
    ) -> Result<Response<HelloResponse>, Status> {
        let theirs = request.into_inner().version.unwrap_or_default();
        check_compatible(&theirs)?;
        Ok(Response::new(HelloResponse {
            version: Some(PROTOCOL_VERSION),
            features: vec!["test".to_owned()],
        }))
    }

    async fn list_workspaces(
        &self,
        _: Request<ListWorkspacesRequest>,
    ) -> Result<Response<ListWorkspacesResponse>, Status> {
        Err(Status::unimplemented("list_workspaces"))
    }

    async fn read_tree(
        &self,
        _: Request<ReadTreeRequest>,
    ) -> Result<Response<ReadTreeResponse>, Status> {
        Err(Status::unimplemented("read_tree"))
    }

    async fn stat_file(
        &self,
        _: Request<StatFileRequest>,
    ) -> Result<Response<StatFileResponse>, Status> {
        Err(Status::unimplemented("stat_file"))
    }

    type ReadFileStream = BoxStream<ReadFileResponse>;

    async fn read_file(
        &self,
        _: Request<ReadFileRequest>,
    ) -> Result<Response<Self::ReadFileStream>, Status> {
        Err(Status::unimplemented("read_file"))
    }

    async fn write_file(
        &self,
        _: Request<Streaming<WriteFileRequest>>,
    ) -> Result<Response<WriteFileResponse>, Status> {
        Err(Status::unimplemented("write_file"))
    }

    async fn read_symlink(
        &self,
        _: Request<ReadSymlinkRequest>,
    ) -> Result<Response<ReadSymlinkResponse>, Status> {
        Err(Status::unimplemented("read_symlink"))
    }

    async fn write_symlink(
        &self,
        _: Request<WriteSymlinkRequest>,
    ) -> Result<Response<WriteSymlinkResponse>, Status> {
        Err(Status::unimplemented("write_symlink"))
    }
}

struct NoControl;

#[tonic::async_trait]
impl VfsControl for NoControl {
    type ControlStream = BoxStream<ControlFromDaemon>;

    async fn control(
        &self,
        _: Request<Streaming<ControlFromJjfsd>>,
    ) -> Result<Response<Self::ControlStream>, Status> {
        Err(Status::unimplemented("control"))
    }
}

async fn serve() -> (tempfile::TempDir, Channel) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(VfsObjectsServer::new(HelloOnly))
            .add_service(VfsControlServer::new(NoControl))
            .serve_with_incoming(UnixListenerStream::new(listener)),
    );
    // The URI is ignored: the connector always dials the socket.
    let channel = Endpoint::try_from("http://[::]:50051")
        .unwrap()
        .connect_with_connector(tower::service_fn(move |_| {
            let socket = socket.clone();
            async move { Ok::<_, std::io::Error>(TokioIo::new(UnixStream::connect(socket).await?)) }
        }))
        .await
        .unwrap();
    (dir, channel)
}

#[tokio::test]
async fn hello_over_a_unix_socket() {
    let (_dir, channel) = serve().await;
    let mut client = VfsObjectsClient::new(channel);
    let response = client
        .hello(HelloRequest {
            version: Some(PROTOCOL_VERSION),
            features: vec![],
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.version, Some(PROTOCOL_VERSION));
    assert_eq!(response.features, vec!["test".to_owned()]);
}

#[tokio::test]
async fn hello_refuses_a_different_major_version() {
    let (_dir, channel) = serve().await;
    let mut client = VfsObjectsClient::new(channel);
    let status = client
        .hello(HelloRequest {
            version: Some(ProtocolVersion {
                major: PROTOCOL_VERSION.major + 1,
                minor: 0,
            }),
            features: vec![],
        })
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
}

#[tokio::test]
async fn unimplemented_rpcs_report_unimplemented() {
    let (_dir, channel) = serve().await;
    let mut objects = VfsObjectsClient::new(channel.clone());
    let status = objects
        .list_workspaces(ListWorkspacesRequest::default())
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Unimplemented);

    let mut control = VfsControlClient::new(channel);
    let status = control
        .control(tokio_stream::iter(Vec::<ControlFromJjfsd>::new()))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Unimplemented);
}

#[test]
fn compatibility_depends_only_on_the_major_version() {
    let same_major = ProtocolVersion {
        major: PROTOCOL_VERSION.major,
        minor: PROTOCOL_VERSION.minor + 7,
    };
    assert!(check_compatible(&same_major).is_ok());
    let other_major = ProtocolVersion {
        major: PROTOCOL_VERSION.major + 1,
        minor: PROTOCOL_VERSION.minor,
    };
    let status = check_compatible(&other_major).unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
}
