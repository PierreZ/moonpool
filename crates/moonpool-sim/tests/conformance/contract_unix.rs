//! Unix socket provider contract: what a Unix stream socket and its file show
//! their application, whether a kernel or the simulation is behind them.

use crate::fixtures::Fixtures;
use futures::{
    future::{join, join4},
    io::{AsyncReadExt, AsyncWriteExt},
};
use moonpool_core::{
    LocalProviders, LocalStorageProvider, LocalUnixListener, LocalUnixSocketProvider, OpenOptions,
};
use std::{
    future::poll_fn,
    io::{self, ErrorKind},
    pin::pin,
    task::Poll,
};

/// Assert everything the documentation of [`UnixSocketProvider`](moonpool_core::UnixSocketProvider) says, with
/// the storage provider of the same process to look at the files.
pub(crate) async fn unix_contract<P: LocalProviders, F: Fixtures>(p: &P, fixtures: &F)
where
    P::Network: LocalUnixSocketProvider,
{
    let (net, disk) = (p.network(), p.storage());
    the_file_outlives_the_listener(net, disk, &fixtures.path("stale")).await;
    a_path_without_a_listener_fails(net, disk, fixtures).await;
    a_listener_follows_its_file(net, disk, fixtures).await;
    bytes_go_both_ways(net, &fixtures.path("echo")).await;
    a_shutdown_ends_one_direction(net).await;
    a_close_is_seen_at_once(net).await;
    a_connection_that_nobody_accepted_is_reset(net, &fixtures.path("reset")).await;
    a_slow_reader_holds_the_writer(net).await;
    accepts_wait_side_by_side(net, &fixtures.path("accepts")).await;
}

fn kind<T>(result: io::Result<T>) -> Option<ErrorKind> {
    result.err().map(|error| error.kind())
}

/// A connection to a new listener at `path`: the client, and the server.
async fn connected<N: LocalUnixSocketProvider>(
    net: &N,
    path: &str,
) -> (N::UnixListener, N::UnixStream, N::UnixStream) {
    let listener = net.bind_unix(path).await.expect("bind_unix");
    let client = net.connect_unix(path).await.expect("connect_unix");
    let server = listener.accept().await.expect("accept");
    (listener, client, server)
}

async fn read<S: futures::AsyncRead + Unpin>(stream: &mut S) -> io::Result<Vec<u8>> {
    let mut buf = [0; 16];
    let len = stream.read(&mut buf).await?;
    Ok(buf[..len].to_vec())
}

async fn the_file_outlives_the_listener<N: LocalUnixSocketProvider, S: LocalStorageProvider>(
    net: &N,
    disk: &S,
    path: &str,
) {
    let nobody = net.connect_unix(path).await;
    assert_eq!(kind(nobody), Some(ErrorKind::NotFound));

    let listener = net.bind_unix(path).await.expect("bind_unix");
    assert!(disk.exists(path).await.expect("exists"));
    let second = net.bind_unix(path).await;
    assert_eq!(kind(second), Some(ErrorKind::AddrInUse));
    net.connect_unix(path).await.expect("somebody listens");

    drop(listener);
    assert!(disk.exists(path).await.expect("exists"));
    let refused = net.connect_unix(path).await;
    assert_eq!(kind(refused), Some(ErrorKind::ConnectionRefused));
    let stale = net.bind_unix(path).await;
    assert_eq!(kind(stale), Some(ErrorKind::AddrInUse));

    disk.delete(path).await.expect("delete");
    let gone = net.connect_unix(path).await;
    assert_eq!(kind(gone), Some(ErrorKind::NotFound));
    let again = net.bind_unix(path).await;
    again.expect("the path is free again");
}

async fn a_path_without_a_listener_fails<P, S, F>(net: &P, disk: &S, fixtures: &F)
where
    P: LocalUnixSocketProvider,
    S: LocalStorageProvider,
    F: Fixtures,
{
    let (file, directory) = (fixtures.path("file"), fixtures.path("directory"));
    disk.open(&file, OpenOptions::create_write())
        .await
        .expect("open");
    disk.create_dir_all(&directory)
        .await
        .expect("create_dir_all");
    let failures = [
        (
            file.clone(),
            ErrorKind::AddrInUse,
            ErrorKind::ConnectionRefused,
        ),
        (
            directory.clone(),
            ErrorKind::AddrInUse,
            ErrorKind::ConnectionRefused,
        ),
        (
            format!("{file}/x"),
            ErrorKind::NotADirectory,
            ErrorKind::NotADirectory,
        ),
        (
            fixtures.path("none/x"),
            ErrorKind::NotFound,
            ErrorKind::NotFound,
        ),
        (
            String::new(),
            ErrorKind::InvalidInput,
            ErrorKind::InvalidInput,
        ),
        (
            "\0name".to_string(),
            ErrorKind::InvalidInput,
            ErrorKind::InvalidInput,
        ),
        (
            "p".repeat(108),
            ErrorKind::InvalidInput,
            ErrorKind::InvalidInput,
        ),
    ];
    for (path, bound, connected) in failures {
        assert_eq!(kind(net.bind_unix(&path).await), Some(bound), "{path:?}");
        assert_eq!(
            kind(net.connect_unix(&path).await),
            Some(connected),
            "{path:?}"
        );
    }

    // A listing shows the file of a socket, but no program can open it.
    let socket = format!("{directory}/socket");
    let _listener = net.bind_unix(&socket).await.expect("bind_unix");
    let names = disk.list_dir(&directory).await.expect("list_dir");
    assert_eq!(names, ["socket"]);
    for options in [
        OpenOptions::read_only(),
        OpenOptions::read_write(),
        OpenOptions::create_write(),
    ] {
        let opened = disk.open(&socket, options).await;
        assert_eq!(opened.err().and_then(|error| error.raw_os_error()), Some(6));
    }
    let created = disk
        .open(&socket, OpenOptions::new().write(true).create_new(true))
        .await;
    assert_eq!(kind(created), Some(ErrorKind::AlreadyExists));
}

async fn a_listener_follows_its_file<N, S, F>(net: &N, disk: &S, fixtures: &F)
where
    N: LocalUnixSocketProvider,
    S: LocalStorageProvider,
    F: Fixtures,
{
    let (old, new) = (fixtures.path("old"), fixtures.path("new"));
    let listener = net.bind_unix(&old).await.expect("bind_unix");
    disk.rename(&old, &new).await.expect("rename");
    let gone = net.connect_unix(&old).await;
    assert_eq!(kind(gone), Some(ErrorKind::NotFound));
    let mut client = net.connect_unix(&new).await.expect("connect_unix");
    let mut server = listener.accept().await.expect("accept");

    // Without its file it keeps the connections it has, and gets no new one.
    disk.delete(&new).await.expect("delete");
    let gone = net.connect_unix(&new).await;
    assert_eq!(kind(gone), Some(ErrorKind::NotFound));
    let (_second, mut other_client, mut other_server) = connected(net, &new).await;
    client.write_all(b"old").await.expect("write_all");
    other_client.write_all(b"new").await.expect("write_all");
    assert_eq!(read(&mut server).await.expect("read"), b"old");
    assert_eq!(read(&mut other_server).await.expect("read"), b"new");

    // An ordinary file takes the path over.
    let file = fixtures.path("over");
    disk.open(&file, OpenOptions::create_write())
        .await
        .expect("open");
    disk.rename(&file, &new).await.expect("rename");
    let refused = net.connect_unix(&new).await;
    assert_eq!(kind(refused), Some(ErrorKind::ConnectionRefused));
}

async fn bytes_go_both_ways<N: LocalUnixSocketProvider>(net: &N, path: &str) {
    let listener = net.bind_unix(path).await.expect("bind_unix");
    // A connection takes bytes before it is accepted, and the oldest one is
    // accepted first.
    let questions = [b"first", b"later"];
    let mut clients = Vec::new();
    for question in questions {
        let mut client = net.connect_unix(path).await.expect("connect_unix");
        client.write_all(question).await.expect("write_all");
        clients.push(client);
    }
    for (client, question) in clients.iter_mut().zip(questions) {
        let mut server = listener.accept().await.expect("accept");
        assert_eq!(read(&mut server).await.expect("read"), question);
        server.write_all(b"answer").await.expect("write_all");
        assert_eq!(read(client).await.expect("read"), b"answer");
    }

    let (mut left, mut right) = net.pair_unix().expect("pair_unix");
    left.write_all(b"to the right").await.expect("write_all");
    right.write_all(b"to the left").await.expect("write_all");
    assert_eq!(read(&mut right).await.expect("read"), b"to the right");
    assert_eq!(read(&mut left).await.expect("read"), b"to the left");
}

async fn a_shutdown_ends_one_direction<N: LocalUnixSocketProvider>(net: &N) {
    let (mut left, mut right) = net.pair_unix().expect("pair_unix");
    left.write_all(b"last").await.expect("write_all");
    left.close().await.expect("close");
    left.close().await.expect("a second close changes nothing");
    assert_eq!(kind(left.write(b"x").await), Some(ErrorKind::BrokenPipe));

    assert_eq!(read(&mut right).await.expect("read"), b"last");
    assert_eq!(read(&mut right).await.expect("the end"), b"");
    right.write_all(b"still open").await.expect("write_all");
    assert_eq!(read(&mut left).await.expect("read"), b"still open");

    drop(right);
    left.close().await.expect("the peer is gone already");
    assert_eq!(read(&mut left).await.expect("the end"), b"");
}

async fn a_close_is_seen_at_once<N: LocalUnixSocketProvider>(net: &N) {
    let (mut left, mut right) = net.pair_unix().expect("pair_unix");
    right.write_all(b"goodbye").await.expect("write_all");
    drop(right);
    assert_eq!(kind(left.write(b"x").await), Some(ErrorKind::BrokenPipe));
    assert_eq!(read(&mut left).await.expect("read"), b"goodbye");
    assert_eq!(read(&mut left).await.expect("the end"), b"");

    // A peer that closes on bytes it did not read says so, once.
    let (mut left, mut right) = net.pair_unix().expect("pair_unix");
    left.write_all(b"unread").await.expect("write_all");
    right.write_all(b"goodbye").await.expect("write_all");
    drop(right);
    assert_eq!(kind(left.write(b"x").await), Some(ErrorKind::BrokenPipe));
    assert_eq!(read(&mut left).await.expect("read"), b"goodbye");
    assert_eq!(
        kind(read(&mut left).await),
        Some(ErrorKind::ConnectionReset)
    );
    assert_eq!(read(&mut left).await.expect("the end"), b"");
}

async fn a_connection_that_nobody_accepted_is_reset<N: LocalUnixSocketProvider>(
    net: &N,
    path: &str,
) {
    let listener = net.bind_unix(path).await.expect("bind_unix");
    let mut client = net.connect_unix(path).await.expect("connect_unix");
    let mut other = net.connect_unix(path).await.expect("connect_unix");
    // One reads while the listener goes, and the other one comes after.
    let (waited, ()) = join(read(&mut client), async { drop(listener) }).await;
    for reset in [waited, read(&mut other).await] {
        assert_eq!(kind(reset), Some(ErrorKind::ConnectionReset));
    }
    assert_eq!(read(&mut client).await.expect("the end"), b"");
    assert_eq!(kind(client.write(b"x").await), Some(ErrorKind::BrokenPipe));
}

async fn a_slow_reader_holds_the_writer<N: LocalUnixSocketProvider>(net: &N) {
    let (mut writer, mut reader) = net.pair_unix().expect("pair_unix");
    let bytes: Vec<u8> = (0..=u8::MAX).cycle().take(1 << 20).collect();
    let accepted = writer.write(&bytes).await.expect("write");
    assert!(accepted < bytes.len(), "the buffer is shorter than 1 MiB");
    {
        let mut second = pin!(writer.write(b"x"));
        let waits = poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx).is_pending())).await;
        assert!(waits, "the buffer is full");
    }
    // The rest goes as the reader makes room for it.
    let mut read = vec![0; bytes.len()];
    let (written, received) = join(
        writer.write_all(&bytes[accepted..]),
        reader.read_exact(&mut read),
    )
    .await;
    written.expect("write_all");
    received.expect("read_exact");
    assert!(read == bytes, "every byte arrives, in order");
}

/// Several accepts can wait on one listener, and one that is dropped takes no
/// connection with it.
async fn accepts_wait_side_by_side<N: LocalUnixSocketProvider>(net: &N, path: &str) {
    let listener = net.bind_unix(path).await.expect("bind_unix");
    {
        let mut dropped = pin!(listener.accept());
        let waits = poll_fn(|cx| Poll::Ready(dropped.as_mut().poll(cx).is_pending())).await;
        assert!(waits, "nobody connected yet");
    }
    let (one, other, mut first, mut second) = join4(
        listener.accept(),
        listener.accept(),
        async { net.connect_unix(path).await.expect("connect_unix") },
        async { net.connect_unix(path).await.expect("connect_unix") },
    )
    .await;
    first.write_all(b"1").await.expect("write_all");
    second.write_all(b"2").await.expect("write_all");
    let mut both = [
        read(&mut one.expect("accept")).await.expect("read"),
        read(&mut other.expect("accept")).await.expect("read"),
    ];
    both.sort();
    assert_eq!(both, [b"1", b"2"]);
}
