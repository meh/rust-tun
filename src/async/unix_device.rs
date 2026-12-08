//            DO WHAT THE FUCK YOU WANT TO PUBLIC LICENSE
//                    Version 2, December 2004
//
// Copyleft (ↄ) meh. <meh@schizofreni.co> | http://meh.schizofreni.co
//
// Everyone is permitted to copy and distribute verbatim or modified
// copies of this license document, and changing it is allowed as long
// as the name is changed.
//
//            DO WHAT THE FUCK YOU WANT TO PUBLIC LICENSE
//   TERMS AND CONDITIONS FOR COPYING, DISTRIBUTION AND MODIFICATION
//
//  0. You just DO WHAT THE FUCK YOU WANT TO.

use core::pin::Pin;
use core::task::{Context, Poll};
use futures_core::ready;
use std::future::Future;
use std::io::IoSlice;
use std::sync::Arc;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::codec::Framed;

use crate::r#async::TunPacketCodec;
use crate::device::AbstractDevice;
use crate::platform::Device;

/// An async TUN device wrapper around a TUN device.
pub struct AsyncDevice {
    inner: Arc<AsyncFd<Device>>,
    read_ready: ReadinessState,
}

/// Returns a shared reference to the underlying Device object.
impl core::ops::Deref for AsyncDevice {
    type Target = Device;

    fn deref(&self) -> &Self::Target {
        self.inner.get_ref()
    }
}

/// Returns a mutable reference to the underlying Device object.
impl core::ops::DerefMut for AsyncDevice {
    fn deref_mut(&mut self) -> &mut Self::Target {
        clear_readiness(&mut self.read_ready);
        Arc::get_mut(&mut self.inner)
            .expect("AsyncDevice readiness future still holds the device")
            .get_mut()
    }
}

impl AsyncDevice {
    /// Create a new `AsyncDevice` wrapping around a `Device`.
    pub fn new(device: Device) -> std::io::Result<AsyncDevice> {
        device.set_nonblock()?;
        Ok(AsyncDevice {
            inner: Arc::new(unsafe { AsyncFd::register(device)? }),
            read_ready: ReadinessState::default(),
        })
    }

    /// Consumes this AsyncDevice and return a Framed object (unified Stream and Sink interface)
    pub fn into_framed(self) -> Framed<Self, TunPacketCodec> {
        let mtu = self.mtu().unwrap_or(crate::DEFAULT_MTU);
        let codec = TunPacketCodec::new(mtu as usize);
        // associate mtu with the capacity of ReadBuf
        Framed::with_capacity(self, codec, mtu as usize)
    }

    /// Split the device into a reader and writer
    pub fn split(mut self) -> std::io::Result<(DeviceWriter, DeviceReader)> {
        clear_readiness(&mut self.read_ready);
        let reader = Arc::clone(&self.inner);
        let writer = reader.clone();
        Ok((DeviceWriter::new(writer)?, DeviceReader::new(reader)?))
    }

    /// Recv a packet from tun device
    pub async fn recv(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        // Linux reports only EPOLLERR once the interface has been deleted,
        // which read readiness alone never wakes for.
        self.inner
            .async_io(Interest::READABLE | Interest::ERROR, |inner| {
                inner.recv(buf)
            })
            .await
    }

    /// Send a packet to tun device
    pub async fn send(&self, buf: &[u8]) -> std::io::Result<usize> {
        let guard = self.inner.writable().await?;
        guard
            .get_ref()
            .async_io(Interest::WRITABLE, |inner| inner.send(buf))
            .await
    }
}

type ReadinessFuture = Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>;
type ReadinessState = std::sync::Mutex<Option<ReadinessFuture>>;

fn clear_readiness(read_ready: &mut ReadinessState) {
    read_ready
        .get_mut()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
}

fn poll_error_readiness(
    inner: &Arc<AsyncFd<Device>>,
    read_ready: &mut ReadinessState,
    cx: &mut Context<'_>,
) -> Poll<std::io::Result<()>> {
    let read_ready = read_ready
        .get_mut()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if read_ready.is_none() {
        let inner = Arc::clone(inner);
        *read_ready = Some(Box::pin(async move {
            let _guard = inner.ready(Interest::READABLE | Interest::ERROR).await?;
            Ok(())
        }));
    }

    let mut readiness = read_ready.take().expect("readiness future was just set");
    match readiness.as_mut().poll(cx) {
        Poll::Pending => {
            *read_ready = Some(readiness);
            Poll::Pending
        }
        Poll::Ready(result) => Poll::Ready(result),
    }
}

impl AsyncRead for AsyncDevice {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        loop {
            ready!(poll_error_readiness(&this.inner, &mut this.read_ready, cx,))?;
            let ready = this.inner.ready(Interest::READABLE | Interest::ERROR);
            tokio::pin!(ready);
            let mut guard = ready!(ready.as_mut().poll(cx))?;
            match guard.try_io(|inner| inner.get_ref().recv(buf.initialize_unfilled())) {
                Ok(result) => return Poll::Ready(result.map(|n| buf.advance(n))),
                Err(_would_block) => continue,
            }
        }
    }
}

impl AsyncWrite for AsyncDevice {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        loop {
            let mut guard = ready!(self.inner.poll_write_ready(cx))?;
            match guard.try_io(|inner| inner.get_ref().send(buf)) {
                Ok(res) => return Poll::Ready(res),
                Err(_wb) => continue,
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        loop {
            let buf = bufs
                .iter()
                .find(|buf| !buf.is_empty())
                .map_or(&[][..], |buf| buf.as_ref());
            let mut guard = ready!(self.inner.poll_write_ready(cx))?;
            match guard.try_io(|inner| inner.get_ref().send(buf)) {
                Ok(res) => return Poll::Ready(res),
                Err(_wb) => continue,
            }
        }
    }

    fn is_write_vectored(&self) -> bool {
        true
    }
}
pub struct DeviceReader {
    inner: std::sync::Arc<AsyncFd<Device>>,
    read_ready: ReadinessState,
}
impl DeviceReader {
    fn new(inner: std::sync::Arc<AsyncFd<Device>>) -> std::io::Result<Self> {
        Ok(Self {
            inner,
            read_ready: ReadinessState::default(),
        })
    }
}
impl AsyncRead for DeviceReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        loop {
            ready!(poll_error_readiness(&this.inner, &mut this.read_ready, cx,))?;
            let ready = this.inner.ready(Interest::READABLE | Interest::ERROR);
            tokio::pin!(ready);
            let mut guard = ready!(ready.as_mut().poll(cx))?;
            match guard.try_io(|inner| inner.get_ref().recv(buf.initialize_unfilled())) {
                Ok(result) => return Poll::Ready(result.map(|n| buf.advance(n))),
                Err(_would_block) => continue,
            }
        }
    }
}

#[derive(Clone)]
pub struct DeviceWriter {
    inner: std::sync::Arc<AsyncFd<Device>>,
}
impl DeviceWriter {
    fn new(inner: std::sync::Arc<AsyncFd<Device>>) -> std::io::Result<Self> {
        Ok(Self { inner })
    }
}

impl AsyncWrite for DeviceWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        loop {
            let mut guard = ready!(self.inner.poll_write_ready(cx))?;
            match guard.try_io(|inner| inner.get_ref().send(buf)) {
                Ok(res) => return Poll::Ready(res),
                Err(_wb) => continue,
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(all(test, not(target_os = "freebsd")))]
mod tests {
    use super::{AsyncDevice, Device, DeviceReader};
    use crate::configuration::Configuration;
    use std::io::IoSlice;
    use std::net::UdpSocket;
    use std::os::fd::IntoRawFd;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn async_device_and_reader_remain_sync() {
        fn assert_sync<T: Sync>() {}

        assert_sync::<AsyncDevice>();
        assert_sync::<DeviceReader>();
    }

    fn async_device_from_socket(socket: UdpSocket) -> AsyncDevice {
        let mut config = Configuration::default();
        #[cfg(target_vendor = "apple")]
        config.platform_config(|platform_config| {
            platform_config.packet_information(false);
        });
        config.raw_fd(socket.into_raw_fd());
        AsyncDevice::new(Device::new(&config).unwrap()).unwrap()
    }

    fn device_with_pending_udp_error() -> AsyncDevice {
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        let destination = listener.local_addr().unwrap();
        drop(listener);

        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(destination).unwrap();
        socket.send(b"trigger ICMP port-unreachable").unwrap();
        async_device_from_socket(socket)
    }

    async fn with_timeout<F: Future>(future: F) -> Option<F::Output> {
        let (timeout_tx, timeout_rx) = futures::channel::oneshot::channel();
        let timeout_thread = std::thread::spawn(move || {
            std::thread::park_timeout(Duration::from_secs(5));
            let _ = timeout_tx.send(());
        });

        let result = futures::future::select(Box::pin(timeout_rx), Box::pin(future)).await;
        timeout_thread.thread().unpark();
        let _ = timeout_thread.join();

        match result {
            futures::future::Either::Left(_) => None,
            futures::future::Either::Right((output, _)) => Some(output),
        }
    }

    fn assert_connection_refused(result: Option<std::io::Result<usize>>) {
        let error = result
            .expect("read did not wake for the socket error")
            .expect_err("read unexpectedly succeeded");
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
    }

    #[tokio::test]
    async fn recv_wakes_for_error_readiness() {
        let device = device_with_pending_udp_error();
        let mut buf = [0; 64];
        assert_connection_refused(with_timeout(device.recv(&mut buf)).await);
    }

    #[tokio::test]
    async fn async_read_wakes_for_error_readiness() {
        let mut device = device_with_pending_udp_error();
        let mut buf = [0; 64];
        assert_connection_refused(with_timeout(device.read(&mut buf)).await);
    }

    #[tokio::test]
    async fn split_device_reader_wakes_for_error_readiness() {
        let device = device_with_pending_udp_error();
        let (_writer, mut reader) = device.split().unwrap();
        let mut buf = [0; 64];
        assert_connection_refused(with_timeout(reader.read(&mut buf)).await);
    }

    #[tokio::test]
    async fn split_succeeds_after_cancelling_a_pending_read() {
        let mut device = async_device_from_socket(UdpSocket::bind("127.0.0.1:0").unwrap());
        let mut buf = [0; 64];
        {
            let mut read = Box::pin(device.read(&mut buf));
            let pending = futures::future::poll_fn(|cx| {
                std::task::Poll::Ready(read.as_mut().poll(cx).is_pending())
            })
            .await;
            assert!(pending);
        }

        device.flush().await.unwrap();

        {
            let mut read = Box::pin(device.read(&mut buf));
            let pending = futures::future::poll_fn(|cx| {
                std::task::Poll::Ready(read.as_mut().poll(cx).is_pending())
            })
            .await;
            assert!(pending);
        }

        let _: &mut Device = &mut device;
        let _split = device.split().unwrap();
    }

    #[tokio::test]
    async fn tokio_split_writes_preserve_pending_reader_wakeup() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(peer.local_addr().unwrap()).unwrap();
        peer.connect(socket.local_addr().unwrap()).unwrap();

        let device = async_device_from_socket(socket);
        let (mut reader, mut writer) = tokio::io::split(device);
        let (pending_tx, pending_rx) = futures::channel::oneshot::channel();
        let reader_task = tokio::spawn(async move {
            let mut buf = [0; 64];
            let mut read = Box::pin(reader.read(&mut buf));
            let mut pending_tx = Some(pending_tx);
            let result = futures::future::poll_fn(|cx| {
                let result = read.as_mut().poll(cx);
                if result.is_pending() {
                    let _ = pending_tx.take().map(|tx| {
                        tx.send(()).expect("pending receiver should still be alive");
                    });
                }
                result
            })
            .await;
            drop(read);
            result.map(|len| (len, buf))
        });

        pending_rx.await.unwrap();
        writer.flush().await.unwrap();
        assert_eq!(writer.write(b"write").await.unwrap(), 5);
        assert_eq!(
            writer
                .write_vectored(&[IoSlice::new(b"vectored")])
                .await
                .unwrap(),
            8
        );
        peer.send(b"incoming packet").unwrap();

        let (len, buf) = with_timeout(reader_task)
            .await
            .expect("reader was not woken after the packet arrived")
            .expect("reader task panicked")
            .expect("read failed");
        assert_eq!(&buf[..len], b"incoming packet");
    }
}
