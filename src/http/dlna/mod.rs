//! UPnP AV MediaServer. Browsing uses the same library as the web API.
//! The returned DLNA resource URLs go through the normal range handler.

mod browse;
mod description;

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use quick_xml::{Reader, events::Event};

use super::{ApiError, App, Result, escape, media, playlist};
use crate::discovery::{CONNECTION, DEVICE, DIRECTORY};

const CONTENT: &str = "ContentDirectory";
const MANAGER: &str = "ConnectionManager";
const XML: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>";
const PROTOCOLS: &str = "http-get:*:video/mp4:*,http-get:*:video/x-matroska:*,http-get:*:video/mpeg:*,http-get:*:video/mp2t:*,http-get:*:video/x-msvideo:*,http-get:*:video/webm:*,http-get:*:audio/mpeg:*,http-get:*:audio/mp4:*,http-get:*:audio/flac:*";

fn service(name: &str) -> Result<&'static str> {
    match name {
        CONTENT => Ok(DIRECTORY),
        MANAGER => Ok(CONNECTION),
        _ => Err(ApiError::missing()),
    }
}

fn xml(text: String) -> Response {
    (
        [("content-type", "text/xml; charset=\"utf-8\""), ("ext", "")],
        text,
    )
        .into_response()
}

fn envelope(content: &str) -> Response {
    xml(format!(
        r#"{XML}<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body>{content}</s:Body></s:Envelope>"#
    ))
}

fn fault(code: u16, text: &str) -> Response {
    let mut response = envelope(&format!(
        r#"<s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring>
           <detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0">
           <errorCode>{code}</errorCode><errorDescription>{text}</errorDescription>
           </UPnPError></detail></s:Fault>"#
    ));
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response
}

pub async fn device(State(app): State<App>) -> Response {
    xml(description::device(&app))
}

pub async fn schema(Path(name): Path<String>) -> Result<Response> {
    service(&name)?;
    Ok(xml(description::scpd(&name)))
}

fn action(bytes: &[u8]) -> Option<String> {
    let mut reader = Reader::from_reader(bytes);
    let mut depth = 0;
    let mut action = None;
    loop {
        let event = reader.read_event().ok()?;
        match &event {
            Event::Start(e) | Event::Empty(e) => {
                let name = e.local_name();
                let name = name.as_ref();
                match depth {
                    0 if name != b"Envelope" => return None,
                    1 if name != b"Body" => return None,
                    2 if action.is_some() => return None,
                    2 => action = Some(std::str::from_utf8(name).ok()?.to_owned()),
                    5.. => return None,
                    _ => {}
                }
                if matches!(event, Event::Start(_)) {
                    depth += 1;
                }
            }
            Event::End(_) => depth -= 1,
            Event::DocType(_) => return None,
            Event::Eof => return action.filter(|_| depth == 0),
            _ => {}
        }
    }
}

pub async fn control(
    State(app): State<App>,
    Path(name): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response> {
    let kind = service(&name)?;
    let Some(action) = action(&bytes) else {
        return Ok(fault(402, "Invalid Args"));
    };
    if let Some(header) = headers.get("soapaction")
        && header.to_str().unwrap_or("").trim_matches('"') != format!("{kind}#{action}")
    {
        return Ok(fault(401, "Invalid Action"));
    }
    let body = match (name.as_str(), action.as_str()) {
        (CONTENT, "GetSystemUpdateID") => format!("<Id>{}</Id>", app.library.revision()),
        (CONTENT, "GetSearchCapabilities") => "<SearchCaps/>".into(),
        (CONTENT, "GetSortCapabilities") => "<SortCaps>dc:title</SortCaps>".into(),
        (CONTENT, "Browse") => {
            let Ok(envelope) = quick_xml::de::from_reader::<_, browse::Envelope>(&bytes[..]) else {
                return Ok(fault(402, "Invalid Args"));
            };
            let request = envelope.body.browse;
            if !request.valid() {
                return Ok(fault(402, "Invalid Args"));
            }
            let Some(result) = request.render(&app, &app.origin(&headers)).await? else {
                return Ok(fault(701, "No Such Object"));
            };
            result
        }
        (MANAGER, "GetProtocolInfo") => format!("<Source>{PROTOCOLS}</Source><Sink/>"),
        (MANAGER, "GetCurrentConnectionIDs") => "<ConnectionIDs>0</ConnectionIDs>".into(),
        (MANAGER, "GetCurrentConnectionInfo") => {
            "<RcsID>-1</RcsID><AVTransportID>-1</AVTransportID><ProtocolInfo/>\
             <PeerConnectionManager/><PeerConnectionID>-1</PeerConnectionID>\
             <Direction>Output</Direction><Status>OK</Status>"
                .into()
        }
        _ => return Ok(fault(401, "Invalid Action")),
    };
    Ok(envelope(&format!(
        r#"<u:{action}Response xmlns:u="{kind}">{body}</u:{action}Response>"#
    )))
}
