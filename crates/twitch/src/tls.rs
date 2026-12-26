//! TLS for `ureq` with ALPN `http/1.1`.
//!
//! `ureq` cannot send ALPN with native-tls, and `gql.twitch.tv` answers a
//! handshake without it with `200 {"data":{}}`. This is `ureq`'s own native-tls
//! transport with that one setting added.

use std::fmt;
use std::io::{Read, Write};
use std::sync::OnceLock;

use native_tls::{HandshakeError, TlsConnector, TlsStream};
use ureq::Error;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, Transport,
    TransportAdapter,
};

#[derive(Default)]
pub(crate) struct AlpnTlsConnector {
    tls: OnceLock<TlsConnector>,
}

impl AlpnTlsConnector {
    /// System roots and certificate verification, both native-tls defaults.
    fn tls(&self) -> Result<&TlsConnector, Error> {
        if let Some(tls) = self.tls.get() {
            return Ok(tls);
        }
        let built = TlsConnector::builder()
            .request_alpns(&["http/1.1"])
            .build()
            .map_err(|e| Error::Other(Box::new(e)))?;
        Ok(self.tls.get_or_init(|| built))
    }
}

impl<In: Transport> Connector<In> for AlpnTlsConnector {
    type Out = Either<In, AlpnTlsTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, Error> {
        let Some(transport) = chained else {
            return Ok(None);
        };
        if !details.needs_tls() || transport.is_tls() {
            return Ok(Some(Either::A(transport)));
        }
        let Some(authority) = details.uri.authority() else {
            return Err(Error::HostNotFound);
        };
        // IPv6 literals are bracketed in the URI.
        let host = authority.host().trim_matches(['[', ']']);

        let mut adapter = TransportAdapter::new(transport.boxed(), details.current_time.clone());
        adapter.set_timeout(details.timeout);
        let stream = self.tls()?.connect(host, adapter).map_err(|e| match e {
            HandshakeError::Failure(e) => Error::Other(Box::new(e)),
            // The adapter blocks, bounded by the timeout.
            HandshakeError::WouldBlock(_) => Error::ConnectionFailed,
        })?;

        let buffers = LazyBuffers::new(
            details.config.input_buffer_size(),
            details.config.output_buffer_size(),
        );
        Ok(Some(Either::B(AlpnTlsTransport { buffers, stream })))
    }
}

impl fmt::Debug for AlpnTlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AlpnTlsConnector")
    }
}

pub(crate) struct AlpnTlsTransport {
    buffers: LazyBuffers,
    stream: TlsStream<TransportAdapter>,
}

impl Transport for AlpnTlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        self.stream.get_mut().set_timeout(timeout);
        self.stream.write_all(&self.buffers.output()[..amount])?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        self.stream.get_mut().set_timeout(timeout);
        let amount = self.stream.read(self.buffers.input_append_buf())?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        self.stream.get_mut().get_mut().is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}

impl fmt::Debug for AlpnTlsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AlpnTlsTransport")
    }
}
