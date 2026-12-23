//! `rpc.rs`: for each interface a module with a `Client`, a `Server` trait
//! and `serve`, over `sap-rpc`; and for each struct with fields that are
//! capabilities or of any type, the accessors capnpc leaves out.

use crate::schema::{Interface, Method, Schemas, Struct};

pub fn generate(schemas: &Schemas) -> String {
    let interfaces = schemas.interfaces.iter().map(interface);
    let structs = schemas.structs.iter().map(accessors);
    interfaces.chain(structs).collect()
}

fn interface(interface: &Interface) -> String {
    let Interface {
        id,
        display_name,
        name,
        methods,
    } = interface;
    let calls: String = methods.iter().enumerate().map(client_method).collect();
    let starts: String = methods.iter().enumerate().map(start_method).collect();
    let served: String = methods.iter().map(server_method).collect();
    let arms: String = methods.iter().enumerate().map(serve_arm).collect();

    format!(
        "
/// `{display_name}`.
#[allow(clippy::all, unused)]
pub mod {name} {{
    use sap_rpc::{{Answer, Answered, Caller, Error, Exception, Gives, Method, Question, Reply}};
    use sap_rpc::{{Request, Start}};

    /// The interface's id.
    pub const INTERFACE: u64 = {id:#x};

    /// Calls the object `.0`, which should have this interface. For each
    /// call, `words` is the memory for its messages (`Caller::call`), and
    /// `build` writes its params.
    #[derive(Clone, Copy, Debug)]
    pub struct Client<C>(pub C);

    impl<C: Caller> Client<C> {{{calls}
    }}

    /// Each method without waiting for its answer (`Connection::wait`).
    impl<C: Start> Client<C> {{{starts}
    }}

    /// An object with this interface. A method not given answers that it
    /// isn't there. What a method writes into its results is only sent if it
    /// returns `Ok`.
    pub trait Server {{{served}
    }}

    /// Answer `request` by calling the method of `server` it asks for.
    pub fn serve(
        server: &mut (impl Server + ?Sized),
        request: &Request<'_>,
        answer: Answer<'_>,
    ) -> Answered {{
        if request.method.interface != INTERFACE {{
            return answer.exception(&Exception::unimplemented());
        }}
        match request.method.ordinal {{{arms}
            _ => answer.exception(&Exception::unimplemented()),
        }}
    }}
}}
"
    )
}

fn client_method((ordinal, method): (usize, &Method)) -> String {
    let Method {
        name,
        params,
        results,
    } = method;
    format!(
        "
        pub fn {name}<'m>(
            &mut self,
            words: &'m mut [u64],
            build: impl FnOnce({params}::Builder<'_>, &mut Gives),
        ) -> Result<Reply<'m, {results}::Owned>, Error> {{
            let method = Method {{ interface: INTERFACE, ordinal: {ordinal} }};
            self.0.call::<{params}::Owned, {results}::Owned>(method, words, build)
        }}"
    )
}

fn start_method((ordinal, method): (usize, &Method)) -> String {
    let Method {
        name,
        params,
        results,
    } = method;
    format!(
        "
        pub fn start_{name}(
            &mut self,
            words: &mut [u64],
            build: impl FnOnce({params}::Builder<'_>, &mut Gives),
        ) -> Result<Question<{results}::Owned>, Error> {{
            let method = Method {{ interface: INTERFACE, ordinal: {ordinal} }};
            self.0.start::<{params}::Owned, {results}::Owned>(method, words, build)
        }}"
    )
}

fn server_method(method: &Method) -> String {
    let Method {
        name,
        params,
        results,
    } = method;
    format!(
        "
        fn {name}(
            &mut self,
            request: &Request<'_>,
            params: {params}::Reader<'_>,
            results: {results}::Builder<'_>,
            gives: &mut Gives,
        ) -> Result<(), Exception> {{
            Err(Exception::unimplemented())
        }}"
    )
}

fn serve_arm((ordinal, method): (usize, &Method)) -> String {
    let Method {
        name,
        params,
        results,
    } = method;
    format!(
        "
            {ordinal} => answer.results::<{results}::Owned>(|results, gives| {{
                let params = request.params::<{params}::Owned>()?;
                server.{name}(request, params, results, gives)
            }}),"
    )
}

/// The accessors of a struct's fields that are capabilities or of any type.
fn accessors(of: &Struct) -> String {
    let mut getters = String::new();
    let mut setters = String::new();
    for field in &of.capabilities {
        let (name, index) = (&field.name, field.index);
        getters += &format!(
            "
    /// The slot this capability arrived in (`Capabilities::get`).
    pub fn {name}_slot(&self, capabilities: &sap_rpc::Capabilities<'_>) -> Option<usize> {{
        capabilities.get(self.reborrow(), {index})
    }}

    /// In a call: the badge of the server's own object this is to
    /// (`Capabilities::own`).
    pub fn {name}_own(&self, capabilities: &sap_rpc::Capabilities<'_>) -> Option<usize> {{
        capabilities.own(self.reborrow(), {index})
    }}

    /// In results on a connection: the object this is
    /// (`Capabilities::import`).
    pub fn {name}_import(
        &self,
        capabilities: &sap_rpc::Capabilities<'_>,
    ) -> Option<sap_rpc::Import> {{
        capabilities.import(self.reborrow(), {index})
    }}"
        );
        setters += &format!(
            "
    /// Send `sent` as this capability.
    pub fn give_{name}(&mut self, gives: &mut sap_rpc::Gives, sent: impl Into<sap_rpc::Sent>) {{
        gives.set(self.reborrow_as_reader(), {index}, sent);
    }}"
        );
    }

    for field in &of.opaque {
        let (name, index) = (&field.name, field.index);
        getters += &format!(
            "
    /// Copy this value, whatever its type (`Request::opaque`).
    pub fn {name}_opaque(
        &self,
        request: &sap_rpc::Request<'_>,
        out: &mut [u64],
        capability: impl FnMut(Option<sap_rpc::Field<'_>>, usize) -> Result<(), sap_rpc::Exception>,
    ) -> Result<usize, sap_rpc::Exception> {{
        request.opaque(self.reborrow(), {index}, out, capability)
    }}"
        );
        setters += &format!(
            "
    /// Set this to `value`, words that `Request::opaque` gave
    /// (`Gives::set_opaque`).
    pub fn set_{name}_opaque<S: Into<sap_rpc::Sent>>(
        &mut self,
        gives: &mut sap_rpc::Gives,
        value: &[u64],
        capabilities: impl IntoIterator<Item = (usize, S)>,
    ) {{
        let field = self.reborrow().init_{name}();
        let start = sap_rpc::place_opaque(field, value);
        gives.set_opaque(self.reborrow_as_reader(), {index}, start, capabilities);
    }}"
        );
    }

    let path = &of.path;
    format!(
        "
#[allow(clippy::all, unused)]
impl {path}::Reader<'_> {{{getters}
}}

#[allow(clippy::all, unused)]
impl {path}::Builder<'_> {{{setters}
}}
"
    )
}
