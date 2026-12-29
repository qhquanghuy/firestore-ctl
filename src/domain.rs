#[cfg(test)]
pub(crate) mod arb;
pub mod diff;
pub mod document;
pub mod duration;
pub mod field;
pub mod ids;
pub mod index;
pub mod nonempty;
pub mod path;
pub mod query;
pub mod shape;
pub mod value;
pub mod write;

pub use diff::{Change, diff, same, same_fields};
pub use document::Document;
pub use duration::{CallDeadline, DeadlineError};
pub use field::{FieldPath, FieldPathError};
pub use ids::{CollectionId, DatabaseId, DbTarget, DocId, IdError, ProjectId};
pub use index::{IndexAdvice, IndexField, IndexMode, IndexSpec, QueryScope, required_index};
pub use nonempty::{EmptyError, NonEmptyVec};
pub use path::{AnyPath, CollectionPath, DocPath, PathError};
pub use query::{
    AggregateQuery, Aggregation, Cursor, Direction, Filter, FilterError, Limit, Op, OrderBy, Query,
    Scope, is_document_name, project,
};
pub use shape::{CollectionShape, FieldShape, ValueType, field_names};
pub use value::{
    DocResourceName, Fields, GeoPoint, GeoPointError, ResourceNameError, Timestamp, UpdateTime,
    Value,
};
pub use write::{
    DeleteDoc, FieldOp, Guard, Plan, Refusal, SetDoc, SetMode, UpdateDoc, Write, WriteError,
    check_field_ops,
};
