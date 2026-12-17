use std::{collections::BTreeMap, fmt::Write};

use super::{App, CONTENT, DEVICE, MANAGER, XML, escape, service};

pub(super) fn device(app: &App) -> String {
    let name = escape(&app.library.settings().friendly_name);
    let uuid = app.library.instance;
    let version = env!("CARGO_PKG_VERSION");
    let mut list = String::new();
    for service_name in [CONTENT, MANAGER] {
        let urn = service(service_name).unwrap();
        let _ = write!(
            list,
            "<service>
               <serviceType>{urn}</serviceType>
               <serviceId>urn:upnp-org:serviceId:{service_name}</serviceId>
               <SCPDURL>/dlna/{service_name}/scpd.xml</SCPDURL>
               <controlURL>/dlna/{service_name}/control</controlURL>
               <eventSubURL/>
             </service>"
        );
    }
    format!(
        r#"{XML}
        <root xmlns="urn:schemas-upnp-org:device-1-0" xmlns:dlna="urn:schemas-dlna-org:device-1-0">
          <specVersion><major>1</major><minor>0</minor></specVersion>
          <device>
            <deviceType>{DEVICE}</deviceType>
            <friendlyName>{name}</friendlyName>
            <manufacturer>CrabServer</manufacturer>
            <modelDescription>CrabServer Media Server</modelDescription>
            <modelName>CrabServer</modelName>
            <modelNumber>{version}</modelNumber>
            <UDN>uuid:{uuid}</UDN>
            <dlna:X_DLNADOC>DMS-1.50</dlna:X_DLNADOC>
            <serviceList>{list}</serviceList>
            <presentationURL>/</presentationURL>
          </device>
        </root>"#
    )
}

type Action = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
);

const DIRECTORY_ACTIONS: &[Action] = &[
    ("GetSearchCapabilities", &[], &["SearchCaps"]),
    ("GetSortCapabilities", &[], &["SortCaps"]),
    ("GetSystemUpdateID", &[], &["Id"]),
    (
        "Browse",
        &[
            "ObjectID",
            "BrowseFlag",
            "Filter",
            "StartingIndex",
            "RequestedCount",
            "SortCriteria",
        ],
        &["Result", "NumberReturned", "TotalMatches", "UpdateID"],
    ),
];

const CONNECTION_ACTIONS: &[Action] = &[
    ("GetProtocolInfo", &[], &["Source", "Sink"]),
    ("GetCurrentConnectionIDs", &[], &["ConnectionIDs"]),
    (
        "GetCurrentConnectionInfo",
        &["ConnectionID"],
        &[
            "RcsID",
            "AVTransportID",
            "ProtocolInfo",
            "PeerConnectionManager",
            "PeerConnectionID",
            "Direction",
            "Status",
        ],
    ),
];

pub(super) fn scpd(name: &str) -> String {
    let definitions = if name == CONTENT {
        DIRECTORY_ACTIONS
    } else {
        CONNECTION_ACTIONS
    };
    let mut actions = String::new();
    let mut variables = BTreeMap::new();
    for &(action, inputs, outputs) in definitions {
        let _ = write!(actions, "<action><name>{action}</name><argumentList>");
        for (direction, names) in [("in", inputs), ("out", outputs)] {
            for &arg in names {
                let (variable, kind) = match arg {
                    "Id" | "UpdateID" => ("SystemUpdateID".to_owned(), "ui4"),
                    "StartingIndex" | "RequestedCount" | "NumberReturned" | "TotalMatches" => {
                        (format!("A_ARG_TYPE_{arg}"), "ui4")
                    }
                    "ConnectionID" | "RcsID" | "AVTransportID" | "PeerConnectionID" => {
                        (format!("A_ARG_TYPE_{arg}"), "i4")
                    }
                    _ => (format!("A_ARG_TYPE_{arg}"), "string"),
                };
                let _ = write!(
                    actions,
                    "<argument><name>{arg}</name><direction>{direction}</direction>\
                     <relatedStateVariable>{variable}</relatedStateVariable></argument>"
                );
                variables.insert(variable, kind);
            }
        }
        actions.push_str("</argumentList></action>");
    }
    let mut states = String::new();
    for (variable, kind) in variables {
        let _ = write!(
            states,
            r#"<stateVariable sendEvents="no"><name>{variable}</name><dataType>{kind}</dataType></stateVariable>"#
        );
    }
    format!(
        r#"{XML}
        <scpd xmlns="urn:schemas-upnp-org:service-1-0">
          <specVersion><major>1</major><minor>0</minor></specVersion>
          <actionList>{actions}</actionList>
          <serviceStateTable>{states}</serviceStateTable>
        </scpd>"#
    )
}
