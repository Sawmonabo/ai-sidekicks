use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rusqlite::Connection;
use tokio::sync::{mpsc, oneshot, watch};

use super::{CommitPosition, CommittedBatch, ThreadLink, WriteQueue};
use crate::database::writer::messages::{MeteredWrite, ThreadRequest, WriteJob, WriteJobOutcome};
use crate::database::writer::{
    DatabaseWriterOptions, ThreadStop, WRITE_QUEUE_CAPACITY, WriteRequest, WriterShared,
};

#[tokio::test]
async fn a_write_beyond_the_cap_waits_until_the_in_flight_write_settles() {
    let (_messages, queue_messages) = mpsc::unbounded_channel();
    let (requests, mut thread_requests) = mpsc::channel(1);
    let (_exit, exit) = oneshot::channel();
    let connection = Connection::open_in_memory().expect("an interrupt source opens");
    let shared = Arc::new(WriterShared {
        stop: Arc::new(ThreadStop::new()),
        interrupt: connection.get_interrupt_handle(),
        is_thread_released: AtomicBool::new(false),
        failure: watch::Sender::new(None),
    });
    let mut queue = WriteQueue::new(
        queue_messages,
        ThreadLink {
            requests,
            exit,
            join: None,
        },
        shared,
        DatabaseWriterOptions::default(),
        watch::Sender::new(CommitPosition::default()),
        watch::Sender::new(None),
    );

    // The queue receives the writer's calculated entry count, so it needs no event rows here.
    let request = |size| WriteRequest {
        job: MeteredWrite {
            job: WriteJob {
                statements: Vec::new(),
                events: Vec::new(),
            },
            meter: None,
            read: None,
        },
        size,
        on_commit: None,
        reply: oneshot::channel().0,
    };
    queue.take_write(request(WRITE_QUEUE_CAPACITY));
    queue.advance();
    let Ok(ThreadRequest::Batch { reply, .. }) = thread_requests.try_recv() else {
        panic!("the write at the cap reaches the thread");
    };

    queue.take_write(request(1));
    assert_eq!(queue.depth, WRITE_QUEUE_CAPACITY);
    assert_eq!(queue.waiting_size, 1);

    reply
        .send(Ok(CommittedBatch {
            outcomes: vec![WriteJobOutcome::Committed {
                statement_results: Vec::new(),
                sequences: Vec::new(),
            }],
            position: CommitPosition {
                batches: 1,
                writes: 1,
            },
            after_commit_failures: Vec::new(),
        }))
        .expect("the queue waits for the thread");
    let wake = queue.next_wake().await;
    queue.handle(wake).await;
    queue.advance();
    assert!(matches!(
        thread_requests.try_recv(),
        Ok(ThreadRequest::Batch { .. })
    ));
}
