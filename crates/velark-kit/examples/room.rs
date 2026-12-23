//! Two clients and a server on loopback. The server sees both the messages
//! and the synthetic encoded voice. No microphone, codec or external service.
use std::{error::Error, time::Duration};
use tokio::time::timeout;
use velark_kit::{Event, Identity, Limits, Node, Room, rooms::RoomEvent};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const LIMIT: Duration = Duration::from_secs(10);

async fn join(server: &mut Node, client: &Node) -> Result<(Room, Room)> {
    let (guest, host) = tokio::join!(client.join("lobby", b"demo"), async {
        loop {
            if let Event::Rooms(RoomEvent::JoinRequest {
                request,
                name,
                ticket,
                ..
            }) = server.next().await?
            {
                // This demo already restricted admission to two generated keys.
                if name == "lobby" && ticket == b"demo" {
                    return Ok::<_, Box<dyn Error>>(server.accept(request).await?);
                }
                server.refuse(request, 1).await?;
            }
        }
    });
    Ok((guest?, host?))
}

async fn demo() -> Result<()> {
    let server = Identity::generate()?;
    let key = server.public();
    let alice = Identity::generate()?;
    let bob = Identity::generate()?;
    let allowed = [alice.public(), bob.public()];
    let limits = Limits::default();
    let mut host = Node::listen("127.0.0.1:0".parse()?, server, allowed, limits).await?;
    let a = Node::connect(host.local_addr(), key, alice, limits).await?;
    let mut b = Node::connect(host.local_addr(), key, bob, limits).await?;
    let (speaker, room) = join(&mut host, &a).await?;
    let (listener, _) = join(&mut host, &b).await?;
    let (alice, bob) = (speaker.member().unwrap(), listener.member().unwrap());
    room.route_voice(alice, 1, &[bob]).await?;

    let (result, served) = tokio::join!(a.call(1, b"ping", Duration::from_secs(2)), async {
        loop {
            if let Event::Calls(request) = host.next().await?
                && let Some(call) = host.start_call(request).await
            {
                if call.method() == 1 && call.body() == b"ping" {
                    call.answer(b"pong").await?;
                    return Ok::<_, Box<dyn Error>>(());
                }
                call.reject(b"no such method").await?;
            }
        }
    });
    served?;
    assert_eq!(result?, b"pong");
    println!("Alice received pong");

    speaker.send(b"hello").await?;
    loop {
        if let Event::Rooms(RoomEvent::Message { from, body, .. }) = host.next().await? {
            room.send_to_others(from, &body).await?;
            break;
        }
    }
    room.set_state(7, b"x=12").await?;
    // Voice is best effort. Send a short sequence while Bob drains his inbox.
    let (sent, heard) = tokio::join!(
        async {
            for i in 0..12 {
                speaker.send_voice(1, i * 20_000, b"encoded unit").await?;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok::<_, Box<dyn Error>>(())
        },
        async {
            let (mut chat, mut position, mut voice) = (false, false, false);
            while !(chat && position && voice) {
                match b.next().await? {
                    Event::Rooms(RoomEvent::Message { from, body, .. }) => {
                        chat = from == alice && body == b"hello";
                    }
                    Event::State(update) if update.room == listener.id() => {
                        position = listener
                            .state()
                            .await?
                            .get(&7)
                            .is_some_and(|v| v == b"x=12");
                    }
                    Event::Voice(frame) => {
                        voice = frame.from == alice
                            && frame.stream == 1
                            && frame.body == b"encoded unit";
                    }
                    _ => {}
                }
            }
            Ok::<_, Box<dyn Error>>(())
        }
    );
    sent?;
    heard?;
    println!("Bob received Alice's greeting, the new position and a voice frame");
    listener.leave().await?;
    speaker.leave().await?;
    tokio::join!(a.close(), b.close());
    host.close().await;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    timeout(LIMIT, demo()).await?
}
