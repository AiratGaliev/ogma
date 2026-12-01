//! Optional Node.js module/package compatibility primitives.
//!
//! This crate is deliberately outside ECMAScript Core and the shared Runtime.
//! It owns package resolution policy, builtin metadata and CommonJS module
//! cache state; an embedding host owns filesystem authority, capabilities and
//! actual JavaScript execution.

#![deny(missing_docs)]

mod commonjs;
mod error;
mod package;
mod registry;
mod resolver;

pub use commonjs::{
    BeginCommonJsLoad, CommonJsModule, CommonJsModuleCache, CommonJsModuleState,
    wrap_commonjs_source,
};
pub use error::NodeCompatError;
pub use package::{
    AuthorizedPackage, PackageFileMetadata, PackageFileSystem, PackageGraph, PackageId,
    StdPackageFileSystem,
};
pub use registry::{
    AdapterAvailability, BuiltinExportMetadata, BuiltinModuleDescriptor, BuiltinOwner,
    BuiltinRegistry, CapabilityRequirement, ImplementationStatus, NODE_PROFILE_VERSION,
    NODE_REFERENCE_VERSION, NativeRequirementId,
};
pub use resolver::{
    BoundRequire, ModuleFormat, ModuleIdentity, NodePackageResolver, ResolutionMode,
    ResolvedNodeModule, ResolverConfig,
};
