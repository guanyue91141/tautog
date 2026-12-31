use super::*;
use tokio::time::{timeout, Duration};
use tokio_tungstenite::{connect_async, MaybeTlsStream};

type Peer = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn start() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/test", listener.local_addr().unwrap());
    tokio::spawn(run(listener, "/test".into()));
    url
}

fn frame(typ: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![typ];
    bytes.extend((body.len() as u16).to_be_bytes());
    bytes.extend(body);
    bytes
}

async fn send(peer: &mut Peer, data: Vec<u8>) {
    peer.send(Message::Binary(data.into())).await.unwrap();
}

async fn receive(peer: &mut Peer) -> Vec<u8> {
    match timeout(Duration::from_secs(3), peer.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        Message::Binary(bytes) => bytes.to_vec(),
        other => panic!("{other:?}"),
    }
}

async fn closed(peer: &mut Peer) {
    assert!(matches!(
        timeout(Duration::from_secs(3), peer.next()).await.unwrap(),
        None | Some(Err(_)) | Some(Ok(Message::Close(_)))
    ));
}

async fn register(url: &str, role: u8, name: &[u8]) -> Peer {
    let mut peer = connect_async(url).await.unwrap().0;
    let request = frame(role, name);
    send(&mut peer, request[..1].to_vec()).await;
    send(&mut peer, request[1..].to_vec()).await;
    assert_eq!(receive(&mut peer).await, frame(OK, &[]));
    peer
}

async fn discover(client: &mut Peer, server: &mut Peer) -> Vec<u8> {
    send(client, frame(FIND, &[4; 128])).await;
    let request = receive(server).await;
    assert_eq!(&request[..3], &[FIND, 0, 136]);
    assert_eq!(&request[11..], &[4; 128]);
    let mut offer = request[3..11].to_vec();
    offer.extend(b"lab");
    frame(OFFER, &offer)
}

#[tokio::test]
async fn registration_deadline_only_closes_unregistered_peers() {
    let url = start().await;
    let mut silent = connect_async(&url).await.unwrap().0;
    let mut partial = connect_async(&url).await.unwrap().0;
    send(&mut partial, vec![SERVER, 0, 3, b'l']).await;
    let mut server = register(&url, SERVER, b"lab").await;
    let mut client = register(&url, CLIENT, b"").await;

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(16)).await;
    tokio::time::resume();
    closed(&mut silent).await;
    closed(&mut partial).await;

    let offer = discover(&mut client, &mut server).await;
    send(&mut server, offer).await;
    assert_eq!(receive(&mut client).await, frame(OFFER, b"lab"));
}

#[tokio::test]
async fn concurrent_discovery_never_splices_an_offer_into_the_session() {
    let url = start().await;
    let mut server = register(&url, SERVER, b"lab").await;
    let mut first = register(&url, CLIENT, b"").await;
    let mut second = register(&url, CLIENT, b"").await;
    let offer = discover(&mut first, &mut server).await;
    send(&mut server, offer).await;
    assert_eq!(receive(&mut first).await, frame(OFFER, b"lab"));
    let pending = discover(&mut second, &mut server).await;

    let mut select = frame(SELECT, b"lab");
    select.extend(b"first payload");
    send(&mut first, select).await;
    assert_eq!(receive(&mut server).await, frame(BIND, b""));
    // The pending OFFER, ACK and first raw bytes share a WebSocket message.
    let mut response = pending;
    response.extend(frame(OK, b""));
    response.extend(b"server payload");
    send(&mut server, response).await;
    assert_eq!(receive(&mut first).await, frame(BIND, b""));
    assert_eq!(receive(&mut first).await, b"server payload");
    assert_eq!(receive(&mut server).await, b"first payload");
    send(&mut first, b"next".to_vec()).await;
    assert_eq!(receive(&mut server).await, b"next");
    drop(first);
    closed(&mut server).await;
}

#[tokio::test]
async fn competing_selections_release_the_loser_before_the_winner_confirms() {
    let url = start().await;
    let mut server = register(&url, SERVER, b"lab").await;
    let mut first = register(&url, CLIENT, b"").await;
    let mut second = register(&url, CLIENT, b"").await;
    for client in [&mut first, &mut second] {
        let offer = discover(client, &mut server).await;
        send(&mut server, offer).await;
        assert_eq!(receive(client).await, frame(OFFER, b"lab"));
    }
    send(&mut first, frame(SELECT, b"lab")).await;
    send(&mut second, frame(SELECT, b"lab")).await;
    assert_eq!(receive(&mut server).await, frame(BIND, b""));
    let winner = tokio::select! {
        _ = closed(&mut first) => &mut second,
        _ = closed(&mut second) => &mut first,
    };
    send(&mut server, frame(OK, &[])).await;
    assert_eq!(receive(winner).await, frame(BIND, b""));
    send(winner, b"winner".to_vec()).await;
    assert_eq!(receive(&mut server).await, b"winner");
}

#[tokio::test]
async fn invalid_ack_closes_both_sides_before_the_session_starts() {
    let url = start().await;
    let mut server = register(&url, SERVER, b"lab").await;
    let mut client = register(&url, CLIENT, b"").await;
    let offer = discover(&mut client, &mut server).await;
    send(&mut server, offer).await;
    assert_eq!(receive(&mut client).await, frame(OFFER, b"lab"));
    send(&mut client, frame(SELECT, b"lab")).await;
    assert_eq!(receive(&mut server).await, frame(BIND, b""));
    send(&mut server, frame(OK, b"x")).await;
    closed(&mut client).await;
    closed(&mut server).await;
}

#[tokio::test]
async fn invalid_listening_paths_are_rejected_at_startup() {
    for path in ["", "test", "/a b", "/a?arg", "/a#foo"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let result = timeout(Duration::from_secs(1), run(listener, path.into()))
            .await
            .unwrap();
        assert!(result.unwrap_err().contains("TAUTOG_PATH"));
    }
}

#[tokio::test]
async fn a_replaced_registration_needs_a_fresh_offer() {
    let url = start().await;
    let mut server = register(&url, SERVER, b"lab").await;
    let mut client = register(&url, CLIENT, b"").await;
    let offer = discover(&mut client, &mut server).await;
    send(&mut server, offer).await;
    assert_eq!(receive(&mut client).await, frame(OFFER, b"lab"));
    let mut replacement = register(&url, SERVER, b"lab").await;
    closed(&mut server).await;
    send(&mut client, frame(SELECT, b"lab")).await;
    closed(&mut client).await;
    let mut another = register(&url, CLIENT, b"").await;
    let _ = discover(&mut another, &mut replacement).await;
}

#[tokio::test]
async fn malformed_directory_frames_and_wrong_paths_close_promptly() {
    let url = start().await;
    assert!(connect_async(format!("{url}/wrong")).await.is_err());
    for body in [
        frame(SERVER, b""),
        frame(CLIENT, b"x"),
        vec![SERVER, 1, 1],
        frame(SERVER, b"name\n"),
    ] {
        let mut peer = connect_async(&url).await.unwrap().0;
        send(&mut peer, body).await;
        closed(&mut peer).await;
    }
    for body in [
        frame(FIND, &[0; 127]),
        frame(SELECT, b"missing"),
        frame(BIND, b""),
    ] {
        let mut peer = register(&url, CLIENT, b"").await;
        send(&mut peer, body).await;
        closed(&mut peer).await;
    }
}
