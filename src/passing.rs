//! The body of a function's answer on its way to the client, and what ends it early.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};
use tokio::time::{sleep, sleep_until, Instant, Sleep};

type Problem = Box<dyn std::error::Error + Send + Sync>;
type Stop = Pin<Box<dyn Future<Output = ()> + Send>>;

/// How long any answer may take, however slowly the client reads it.
const WHOLE: Duration = Duration::from_secs(15 * 60);
/// How long a stream may say nothing.
const PAUSE: Duration = Duration::from_secs(60);

/// How many bytes an answer may have.
pub fn most(stream: bool) -> u64 {
    match stream {
        true => 100 << 20,
        false => 10 << 20,
    }
}

/// What an answer may take.
struct Limits {
    bytes: u64,
    whole: Duration,
    /// How long the function may write nothing. Without it, `deadline` is for all that it writes.
    pause: Option<Duration>,
}

pub struct Passing<B> {
    body: B,
    left: u64,
    whole: Pin<Box<Sleep>>,
    /// When the function has to have written more.
    deadline: Pin<Box<Sleep>>,
    pause: Option<Duration>,
    /// Whether it is being waited for, and not the client.
    waiting: bool,
    stop: Option<Stop>,
}

impl<B> Passing<B> {
    /// The function has ended, and all has to be here by `deadline`.
    pub fn held(body: B, deadline: Instant) -> Self {
        let limits = Limits {
            bytes: most(false),
            whole: WHOLE,
            pause: None,
        };
        let mut passing = Self::new(body, limits, None);
        passing.deadline = Box::pin(sleep_until(deadline));
        passing
    }

    /// The function is still writing. It ends early if `stop` completes.
    pub fn stream(body: B, stop: impl Future<Output = ()> + Send + 'static) -> Self {
        let limits = Limits {
            bytes: most(true),
            whole: WHOLE,
            pause: Some(PAUSE),
        };
        Self::new(body, limits, Some(Box::pin(stop)))
    }

    fn new(body: B, limits: Limits, stop: Option<Stop>) -> Self {
        Self {
            body,
            left: limits.bytes,
            whole: Box::pin(sleep(limits.whole)),
            deadline: Box::pin(sleep(limits.whole)),
            pause: limits.pause,
            waiting: false,
            stop,
        }
    }
}

impl<B> Body for Passing<B>
where
    B: Body<Data = Bytes, Error: std::error::Error + Send + Sync + 'static> + Unpin,
{
    type Data = Bytes;
    type Error = Problem;

    /// After an error the connection breaks off, so that the client does not take a part for all.
    fn poll_frame(
        mut self: Pin<&mut Self>,
        task: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Problem>>> {
        let this = &mut *self;
        let early = |why: &str| Poll::Ready(Some(Err(why.into())));
        if this.whole.as_mut().poll(task).is_ready() {
            return early("it took too long");
        }
        if let Some(stop) = &mut this.stop {
            if stop.as_mut().poll(task).is_ready() {
                return early("gatehouse stops");
            }
        }
        match Pin::new(&mut this.body).poll_frame(task) {
            Poll::Ready(Some(Ok(frame))) => {
                this.waiting = false;
                let length = frame.data_ref().map_or(0, |data| data.len() as u64);
                match this.left.checked_sub(length) {
                    Some(left) => {
                        this.left = left;
                        Poll::Ready(Some(Ok(frame)))
                    }
                    None => early("it is too large"),
                }
            }
            Poll::Ready(Some(Err(problem))) => {
                let text = telegraph::client::describe(&problem);
                early(&format!("roundhouse did not finish it: {text}"))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => {
                if let Some(pause) = this.pause.filter(|_| !this.waiting) {
                    this.deadline.as_mut().reset(Instant::now() + pause);
                }
                this.waiting = true;
                match this.deadline.as_mut().poll(task) {
                    Poll::Ready(()) => early("the function wrote nothing for too long"),
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;
    use tokio::sync::mpsc;

    use super::*;

    /// What the test sends, when it does.
    struct Sent(mpsc::Receiver<&'static str>);

    impl Body for Sent {
        type Data = Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            task: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
            let polled = self.0.poll_recv(task);
            polled.map(|text| Some(Ok(Frame::data(Bytes::from_static(text?.as_bytes())))))
        }
    }

    const SHORT: Duration = Duration::from_millis(200);

    fn passing(whole: Duration) -> (mpsc::Sender<&'static str>, Passing<Sent>) {
        let (send, sent) = mpsc::channel(1);
        let limits = Limits {
            bytes: 100,
            whole,
            pause: Some(SHORT),
        };
        (send, Passing::new(Sent(sent), limits, None))
    }

    async fn problem(body: &mut Passing<Sent>) -> String {
        let frame = body.frame().await.expect("it ended well");
        frame.expect_err("there was more").to_string()
    }

    #[tokio::test]
    async fn a_pause_may_last_only_so_long_but_there_may_be_many() {
        let (send, mut body) = passing(WHOLE);
        let writes = tokio::spawn(async move {
            for _ in 0..6 {
                sleep(SHORT / 2).await;
                send.send("more").await.unwrap();
            }
            send
        });
        for _ in 0..6 {
            body.frame().await.unwrap().unwrap();
        }
        let _send = writes.await.unwrap();
        assert!(problem(&mut body).await.contains("wrote nothing"));
    }

    /// A client that takes its time is no pause of the function.
    #[tokio::test]
    async fn the_pause_begins_when_the_function_is_waited_for() {
        let (send, mut body) = passing(WHOLE);
        send.send("one").await.unwrap();
        body.frame().await.unwrap().unwrap();
        sleep(SHORT * 2).await;
        tokio::spawn(async move {
            sleep(SHORT / 4).await;
            let _ = send.send("two").await;
        });
        assert!(body.frame().await.unwrap().is_ok());
    }

    /// Also if there is always more to send, as with a client that reads very slowly.
    #[tokio::test]
    async fn no_answer_lasts_for_ever() {
        let (send, mut body) = passing(SHORT);
        send.send("one").await.unwrap();
        body.frame().await.unwrap().unwrap();
        send.send("two").await.unwrap();
        sleep(SHORT * 2).await;
        assert!(problem(&mut body).await.contains("too long"));
    }
}
