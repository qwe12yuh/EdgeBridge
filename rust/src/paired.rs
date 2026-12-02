// SPDX-License-Identifier: MIT

use std::io::{self, BufReader, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
};

use crate::wire::{self, Frame};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_secs(3);

pub struct Identity {
    pub certificate: CertificateDer<'static>,
    pub private_key: PrivateKeyDer<'static>,
}

pub struct Paired<S> {
    stream: BufReader<S>,
}

impl<S: io::Read + Write> Paired<S> {
    pub fn send(&mut self, frame: &Frame) -> io::Result<()> {
        wire::write_frame(self.stream.get_mut(), frame)
    }

    pub fn receive(&mut self) -> io::Result<Option<Frame>> {
        wire::read_frame(&mut self.stream)
    }

    pub(crate) fn reader(&mut self) -> &mut BufReader<S> {
        &mut self.stream
    }

    pub(crate) fn writer(&mut self) -> &mut S {
        self.stream.get_mut()
    }
}

pub fn connect(
    mut socket: TcpStream,
    identity: Identity,
    expected: CertificateDer<'static>,
    name: ServerName<'static>,
) -> io::Result<Paired<StreamOwned<ClientConnection, TcpStream>>> {
    prepare_socket(&socket)?;
    let config = ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_root_certificates(roots(expected.clone())?)
        .with_client_auth_cert(vec![identity.certificate], identity.private_key)
        .map_err(io::Error::other)?;
    let mut client = ClientConnection::new(Arc::new(config), name).map_err(io::Error::other)?;
    while client.is_handshaking() {
        client.complete_io(&mut socket)?;
    }
    check_peer(&socket, client.peer_certificates(), &expected)?;
    Ok(Paired {
        stream: BufReader::new(StreamOwned::new(client, socket)),
    })
}

pub fn accept(
    mut socket: TcpStream,
    identity: Identity,
    expected: CertificateDer<'static>,
) -> io::Result<Paired<StreamOwned<ServerConnection, TcpStream>>> {
    prepare_socket(&socket)?;
    let verifier = WebPkiClientVerifier::builder(Arc::new(roots(expected.clone())?))
        .build()
        .map_err(io::Error::other)?;
    let config = ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.certificate], identity.private_key)
        .map_err(io::Error::other)?;
    let mut server = ServerConnection::new(Arc::new(config)).map_err(io::Error::other)?;
    while server.is_handshaking() {
        server.complete_io(&mut socket)?;
    }
    check_peer(&socket, server.peer_certificates(), &expected)?;
    Ok(Paired {
        stream: BufReader::new(StreamOwned::new(server, socket)),
    })
}

fn roots(cert: CertificateDer<'static>) -> io::Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    roots.add(cert).map_err(io::Error::other)?;
    Ok(roots)
}

fn prepare_socket(socket: &TcpStream) -> io::Result<()> {
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    socket.set_write_timeout(Some(HANDSHAKE_TIMEOUT))
}

fn check_peer(
    socket: &TcpStream,
    chain: Option<&[CertificateDer<'_>]>,
    expected: &CertificateDer<'_>,
) -> io::Result<()> {
    if chain.and_then(|items| items.first()) != Some(expected) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected peer certificate",
        ));
    }
    socket.set_read_timeout(Some(IO_TIMEOUT))?;
    socket.set_write_timeout(Some(IO_TIMEOUT))
}
