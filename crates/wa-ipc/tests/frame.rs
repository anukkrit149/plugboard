use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wa_ipc::{FrameError, MAX_FRAME, read_frame, write_frame};

#[tokio::test]
async fn frame_round_trips() {
    let (mut a, mut b) = tokio::io::duplex(4096);
    write_frame(&mut a, &vec!["hello".to_owned()])
        .await
        .unwrap();
    let got: Option<Vec<String>> = read_frame(&mut b).await.unwrap();
    assert_eq!(got.unwrap(), ["hello"]);
}

#[tokio::test]
async fn oversized_frame_is_rejected_without_allocating() {
    let (mut a, mut b) = tokio::io::duplex(64);
    a.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
    let got = read_frame::<_, serde_json::Value>(&mut b).await;
    assert!(matches!(got, Err(FrameError::TooLarge)));
}

#[tokio::test]
async fn oversized_write_is_refused() {
    let (mut a, mut b) = tokio::io::duplex(64);
    let huge = "x".repeat(MAX_FRAME + 1);
    assert!(matches!(
        write_frame(&mut a, &huge).await,
        Err(FrameError::TooLarge)
    ));
    drop(a);
    let mut rest = Vec::new();
    b.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "nothing partial reached the peer");
}

#[tokio::test]
async fn clean_close_reads_as_none() {
    let (a, mut b) = tokio::io::duplex(64);
    drop(a);
    assert!(
        read_frame::<_, serde_json::Value>(&mut b)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn truncated_frame_is_an_error() {
    let (mut a, mut b) = tokio::io::duplex(64);
    a.write_all(&10u32.to_be_bytes()).await.unwrap();
    a.write_all(b"abc").await.unwrap();
    drop(a);
    assert!(read_frame::<_, serde_json::Value>(&mut b).await.is_err());
}

#[tokio::test]
async fn invalid_json_is_an_error() {
    let (mut a, mut b) = tokio::io::duplex(64);
    a.write_all(&3u32.to_be_bytes()).await.unwrap();
    a.write_all(b"{{{").await.unwrap();
    assert!(matches!(
        read_frame::<_, serde_json::Value>(&mut b).await,
        Err(FrameError::Invalid)
    ));
}

#[test]
fn role_debug_never_prints_the_token() {
    let role = wa_ipc::Role::Bridge {
        grant_token: Some("secret-token".to_owned()),
    };
    assert!(!format!("{role:?}").contains("secret-token"));
}
