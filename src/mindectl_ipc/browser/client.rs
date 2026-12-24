// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    Failure, MAX_FRAME, Result, frames,
    json::{self, Json, obj},
    procfs::Endpoint,
    ws::WebSocket,
};
use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;

enum Wire {
    WebSocket(WebSocket),
    Pipe(BufReader<UnixStream>),
    Gecko(BufReader<TcpStream>),
}
pub struct Client {
    wire: Wire,
    seq: usize,
    session: Option<Json>,
    verified_global: Option<Json>,
}
const ACTIVE: &str = "document.visibilityState === \"visible\" && document.hasFocus()";
impl Client {
    pub fn open(endpoint: &Endpoint) -> Result<Self> {
        let wire = match endpoint {
            Endpoint::Pipe { .. } => Wire::Pipe(BufReader::new(endpoint.unix()?)),
            Endpoint::Tcp { gecko: true, .. } => Wire::Gecko(BufReader::new(endpoint.tcp()?)),
            _ => Wire::WebSocket(WebSocket::open(endpoint)?),
        };
        let mut client = Self {
            wire,
            seq: 0,
            session: None,
            verified_global: None,
        };
        if client.gecko() {
            let hello = client.receive()?;
            if hello.get("applicationType") != Some(&"gecko".into())
                || hello.get("marionetteProtocol") != Some(&3usize.into())
            {
                return Err(Failure::new(
                    "invalid-handshake",
                    "Expected Gecko Marionette protocol 3",
                ));
            }
            client.call("NewSession", obj!("capabilities"=>obj!()), false)?;
        }
        Ok(client)
    }
    pub fn gecko(&self) -> bool {
        matches!(self.wire, Wire::Gecko(_))
    }
    fn receive(&mut self) -> Result<Json> {
        match &mut self.wire {
            Wire::WebSocket(ws) => ws.receive(),
            Wire::Pipe(r) => match frames::read(r, MAX_FRAME)? {
                frames::Frame::Message(v) => Ok(v),
                _ => Err(Failure::new("frame-limit", "CDP pipe message too large")),
            },
            Wire::Gecko(r) => {
                let (mut n, mut digits) = (0usize, 0);
                loop {
                    let mut b = [0];
                    r.read_exact(&mut b)?;
                    if b[0] == b':' {
                        break;
                    }
                    if !b[0].is_ascii_digit() || digits == 9 {
                        return Err(Failure::new(
                            "invalid-frame",
                            "Invalid Marionette message length",
                        ));
                    }
                    n = n * 10 + usize::from(b[0] - b'0');
                    digits += 1;
                }
                if digits == 0 || n > MAX_FRAME {
                    return Err(Failure::new(
                        "frame-limit",
                        "Invalid Marionette message size",
                    ));
                }
                let mut data = vec![0; n];
                r.read_exact(&mut data)?;
                json::parse(&data)
            }
        }
    }
    pub fn call(&mut self, method: &str, params: Json, target: bool) -> Result<Json> {
        self.seq += 1;
        let seq = Json::from(self.seq);
        let error = |v: &Json| {
            Failure::new(
                "protocol-error",
                v.get("message")
                    .and_then(|v| v.string().ok())
                    .unwrap_or(method),
            )
        };
        if let Wire::Gecko(r) = &mut self.wire {
            let data = Json::Array(vec![
                0usize.into(),
                seq.clone(),
                format!("WebDriver:{method}").into(),
                params,
            ])
            .compact();
            write!(r.get_mut(), "{}:{data}", data.len())?;
            loop {
                let msg = self.receive()?;
                if let Json::Array(arr) = msg
                    && let [kind, n, err, result] = arr.as_slice()
                    && kind == &1usize.into()
                    && n == &seq
                {
                    if err != &Json::Null {
                        return Err(error(err));
                    }
                    return Ok(result.get("value").unwrap_or(result).clone());
                }
            }
        }
        let mut request = obj!("id"=>seq.clone(),"method"=>method,"params"=>params);
        if target {
            request.set(
                "sessionId",
                self.session
                    .clone()
                    .ok_or_else(|| Failure::browser("Missing CDP session"))?,
            )?
        }
        let mut bytes = request.compact().into_bytes();
        match &mut self.wire {
            Wire::WebSocket(ws) => ws.send(&bytes)?,
            Wire::Pipe(r) => {
                bytes.push(0);
                r.get_mut().write_all(&bytes)?
            }
            Wire::Gecko(_) => unreachable!(),
        }
        loop {
            let msg = self.receive()?;
            if msg.get("id") == Some(&seq) {
                if let Some(err) = msg.get("error") {
                    return Err(error(err));
                }
                return msg.field("result").cloned();
            }
        }
    }
    pub fn tabs(&mut self) -> Result<Vec<Json>> {
        if !self.gecko() {
            let result = self.call("Target.getTargets", obj!(), false)?;
            return result.field("targetInfos")?.array()?.iter().filter(|item|item.get("type")==Some(&"page".into())).map(|v|Ok(obj!(
                "id"=>v.field("targetId")?.clone(),"title"=>v.field("title")?.clone(),"url"=>v.field("url")?.clone()))).collect();
        }
        let handles = self.call("GetWindowHandles", obj!(), false)?;
        let current = self.call("GetWindowHandle", obj!(), false)?;
        let mut selected = &current;
        let result = (|| {
            let mut tabs = vec![];
            for handle in handles.array()? {
                if selected != handle {
                    self.select(handle)?;
                    selected = handle
                }
                tabs.push(obj!("id"=>handle.clone(),"title"=>self.call("GetTitle",obj!(),false)?,"url"=>self.call("GetCurrentURL",obj!(),false)?))
            }
            Ok(tabs)
        })();
        if selected != &current {
            self.select(&current)?
        }
        result
    }
    pub fn select(&mut self, handle: &Json) -> Result<()> {
        if self.gecko() {
            self.call(
                "SwitchToWindow",
                obj!("handle"=>handle.clone(),"focus"=>false),
                false,
            )?;
        } else {
            self.session = Some(
                self.call(
                    "Target.attachToTarget",
                    obj!("targetId"=>handle.clone(),"flatten"=>true),
                    false,
                )?
                .field("sessionId")?
                .clone(),
            )
        }
        Ok(())
    }
    pub fn active(&mut self) -> Result<bool> {
        let params = if self.gecko() {
            obj!("sandbox"=>"minde-target","newSandbox"=>true)
        } else {
            let mut params = self.world_params("minde-browser")?;
            params.set(
                "expression",
                format!("({ACTIVE}) ? globalThis : null").into(),
            )?;
            let result = self.call("Runtime.evaluate", params, true)?;
            self.verified_global = result.field("result")?.get("objectId").cloned();
            return Ok(self.verified_global.is_some());
        };
        Ok(self.evaluate(ACTIVE, params)? == Json::Bool(true))
    }
    fn world_params(&mut self, name: &str) -> Result<Json> {
        let tree = self.call("Page.getFrameTree", obj!(), true)?;
        let frame = tree.field("frameTree")?.field("frame")?.field("id")?;
        let world = self.call(
            "Page.createIsolatedWorld",
            obj!("frameId"=>frame.clone(),"worldName"=>name),
            true,
        )?;
        Ok(obj!("contextId"=>world.field("executionContextId")?.clone()))
    }
    pub fn evaluate_helper(&mut self, expression: impl Into<Json>) -> Result<Json> {
        if self.gecko() {
            return self.evaluate(expression, obj!());
        }
        // The remote object belongs to the exact isolated world that passed
        // the focus check. Navigation destroys it, even across renderers.
        let global = self
            .verified_global
            .take()
            .ok_or_else(|| Failure::browser("Missing verified context"))?;
        let Json::String(source) = expression.into() else {
            return Err(Failure::browser("Expected script source"));
        };
        let function = source.wrapped("function () { return (", "\n); }");
        let reply = self.call("Runtime.callFunctionOn", obj!("objectId"=>global,"functionDeclaration"=>Json::String(function),"awaitPromise"=>true,"returnByValue"=>true), true)?;
        Self::evaluation_value(reply)
    }
    pub fn evaluate(&mut self, expression: impl Into<Json>, mut params: Json) -> Result<Json> {
        if self.gecko() {
            let Json::String(source) = expression.into() else {
                return Err(Failure::browser("Expected script source"));
            };
            params.set("script", Json::String(source.wrapped("return (\n", "\n);")))?;
            params.set("args", Json::Array(vec![]))?;
            self.call("ExecuteScript", params, false)
        } else {
            params.set("expression", expression.into())?;
            params.set("returnByValue", true.into())?;
            params.set("awaitPromise", true.into())?;
            let reply = self.call("Runtime.evaluate", params, true)?;
            Self::evaluation_value(reply)
        }
    }
    fn evaluation_value(reply: Json) -> Result<Json> {
        if let Some(d) = reply.get("exceptionDetails") {
            let message = d
                .get("exception")
                .and_then(|e| e.get("description"))
                .or_else(|| d.get("text"))
                .and_then(|v| v.string().ok())
                .unwrap_or("None");
            return Err(Failure::new("javascript-error", message));
        }
        Ok(reply
            .field("result")?
            .get("value")
            .cloned()
            .unwrap_or(Json::Null))
    }
    pub fn upload_file(&mut self, selector: &Json, file: &str) -> Result<Json> {
        let path = std::fs::canonicalize(file)
            .map_err(|_| Failure::new("invalid-path", format!("File does not exist: {file}")))?;
        if !path.is_file() {
            return Err(Failure::new(
                "invalid-path",
                format!("Path is not a regular file: {file}"),
            ));
        }
        let abs = path.to_string_lossy().into_owned();
        if self.gecko() {
            let found = self.call(
                "FindElements",
                obj!("using"=>"css selector","value"=>selector.clone()),
                false,
            )?;
            let elements = found.array()?;
            if elements.len() != 1 {
                return Err(Failure::new(
                    if elements.is_empty() {
                        "not-found"
                    } else {
                        "ambiguous"
                    },
                    "upload failed for the selected element",
                ));
            }
            let Some(id) = elements[0]
                .get("element-6066-11e4-a52e-4f735466cecf")
                .or_else(|| elements[0].get("ELEMENT"))
            else {
                return Err(Failure::browser("Missing WebDriver element identifier"));
            };
            self.call(
                "ElementSendKeys",
                obj!("id"=>id.clone(),"text"=>Json::from(abs)),
                false,
            )?;
            return Ok(Json::Bool(true));
        }
        let global = self
            .verified_global
            .take()
            .ok_or_else(|| Failure::browser("Missing verified context"))?;
        let function = format!(
            "function () {{\n\
             const matches = document.querySelectorAll({});\n\
             if (matches.length !== 1) return null;\n\
             const el = matches[0];\n\
             if (!(el instanceof HTMLInputElement) || el.type !== \"file\" || el.matches(\":disabled\")) return null;\n\
             return el;\n\
             }}",
            selector.output()
        );
        let reply = self.call(
            "Runtime.callFunctionOn",
            obj!("objectId"=>global,"functionDeclaration"=>Json::from(function),"awaitPromise"=>false,"returnByValue"=>false),
            true,
        )?;
        let Some(object_id) = reply.field("result")?.get("objectId").cloned() else {
            return Err(Failure::new(
                "invalid-target",
                "Selector must match one enabled file input",
            ));
        };
        self.call(
            "DOM.setFileInputFiles",
            obj!("objectId"=>object_id,"files"=>Json::Array(vec![Json::from(abs)])),
            true,
        )?;
        Ok(Json::Bool(true))
    }
    pub fn screenshot(&mut self) -> Result<Json> {
        if self.gecko() {
            self.call("TakeScreenshot", obj!("full"=>false), false)
        } else {
            self.call("Page.captureScreenshot", obj!("format"=>"png"), true)?
                .field("data")
                .cloned()
        }
    }
}
