use std::convert::Infallible;
use std::ops::ControlFlow;

use thiserror::Error;

use crate::domain::{
    AggregateQuery, Aggregation, Change, CollectionId, CollectionPath, CollectionShape, Cursor,
    DatabaseId, DbTarget, DocPath, Document, FieldPath, Fields, IndexAdvice, Limit, Plan, Query,
    Refusal, Scope, UpdateTime, Write, diff, project, required_index,
};
use crate::policy::{PolicyError, WriteAccess, WriteDenied, WritePolicy};
use crate::port::{AggregateResult, Firestore, GatewayError, IndexInfo, Written};

#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Get(DocPath),
    Query(Query),
    // A resume is a scan, so it ignores the limit; the CLI cannot build one with a limit.
    Resume {
        query: Query,
        after: DocPath,
    },
    Aggregate(AggregateQuery),
    Collections(Option<DocPath>),
    Indexes(CollectionId),
    Databases,
    Describe {
        collection: CollectionPath,
        sample: Limit,
    },
    Write(Write),
    // A read: it needs no write access.
    Preview(Write),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Preview {
    pub target: DbTarget,
    pub path: DocPath,
    /// `None`: there was no document.
    pub read: Option<UpdateTime>,
    pub outcome: Result<Planned, GatewayError>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub changes: Vec<Change>,
    pub guarded: Write,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    Document(Document),
    Documents {
        docs: Vec<Document>,
        select: Option<Vec<FieldPath>>,
    },
    Aggregate(AggregateResult),
    Collections(Vec<CollectionId>),
    Indexes(Vec<IndexInfo>),
    Databases(Vec<DatabaseId>),
    Described {
        collection: CollectionPath,
        sample: Limit,
        shape: CollectionShape,
    },
    Written {
        path: DocPath,
        result: Written,
    },
    // Boxed: it is several times the size of the other variants.
    Preview(Box<Preview>),
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AppError {
    #[error(transparent)]
    Gateway(GatewayError),
    #[error("the query requires an index that does not exist")]
    MissingIndex {
        advice: Option<IndexAdvice>,
        console_url: Option<String>,
    },
    #[error(transparent)]
    WritesDisabled(WriteDenied),
    #[error(transparent)]
    Policy(#[from] PolicyError),
    #[error("document not found: {0}")]
    NotFound(DocPath),
    #[error("{0}")]
    Input(String),
}

#[derive(Debug, Clone)]
pub struct Context {
    pub target: DbTarget,
    pub policy: WritePolicy,
}

/// Obtainable only from [`authorize`], so [`run`] cannot be handed an unauthorized write.
#[derive(Debug)]
pub struct Authorized(Cleared);

#[derive(Debug)]
enum Cleared {
    Get(DocPath),
    Query(Query),
    Resume(Query, DocPath),
    Aggregate(AggregateQuery),
    Collections(Option<DocPath>),
    Indexes(CollectionId),
    Databases,
    Describe(CollectionPath, Limit),
    Write(Write, WriteAccess),
    Preview(Write, DbTarget),
}

impl Authorized {
    /// The query to read with [`scan_from`] and the document to start after: a query without a
    /// limit, or a resume.
    #[must_use]
    pub fn scan(&self) -> Option<(&Query, Option<&DocPath>)> {
        match &self.0 {
            Cleared::Query(q) => q.limit.is_none().then_some((q, None)),
            Cleared::Resume(q, after) => Some((q, Some(after))),
            Cleared::Get(_)
            | Cleared::Aggregate(_)
            | Cleared::Collections(_)
            | Cleared::Indexes(_)
            | Cleared::Databases
            | Cleared::Describe(..)
            | Cleared::Write(..)
            | Cleared::Preview(..) => None,
        }
    }

    /// The database list belongs to the project, so its connection names no database.
    #[must_use]
    pub fn names_database(&self) -> bool {
        match &self.0 {
            Cleared::Databases => false,
            Cleared::Get(_)
            | Cleared::Query(_)
            | Cleared::Resume(..)
            | Cleared::Aggregate(_)
            | Cleared::Collections(_)
            | Cleared::Indexes(_)
            | Cleared::Describe(..)
            | Cleared::Write(..)
            | Cleared::Preview(..) => true,
        }
    }
}

pub fn authorize(ctx: &Context, req: Request) -> Result<Authorized, AppError> {
    match req {
        Request::Write(w) => ctx
            .policy
            .authorize(&ctx.target)
            .map(|access| Cleared::Write(w, access))
            .map_err(AppError::WritesDisabled),
        Request::Preview(w) => Ok(Cleared::Preview(w, ctx.target.clone())),
        Request::Get(p) => Ok(Cleared::Get(p)),
        Request::Query(q) => Ok(Cleared::Query(q)),
        Request::Resume { query, after } => Ok(Cleared::Resume(query, after)),
        Request::Aggregate(a) => Ok(Cleared::Aggregate(a)),
        Request::Collections(parent) => Ok(Cleared::Collections(parent)),
        Request::Indexes(c) => Ok(Cleared::Indexes(c)),
        Request::Databases => Ok(Cleared::Databases),
        Request::Describe { collection, sample } => Ok(Cleared::Describe(collection, sample)),
    }
    .map(Authorized)
}

// Firestore has no random sample; the first N by document id is the sample.
#[must_use]
pub fn sample_query(scope: Scope, size: Limit) -> Query {
    Query {
        scope,
        filters: Vec::new(),
        order: Vec::new(),
        limit: Some(size),
        offset: 0,
        select: None,
    }
}

pub async fn run<F: Firestore>(fs: &F, req: Authorized) -> Result<Output, AppError> {
    match req.0 {
        Cleared::Write(w, access) => fs
            .write(&w, &access)
            .await
            .map(|result| Output::Written {
                path: w.path().clone(),
                result,
            })
            .map_err(AppError::Gateway),
        Cleared::Preview(w, target) => {
            let current = fs.get(w.path()).await.map_err(AppError::Gateway)?;
            preview(target, &w, current).map(|p| Output::Preview(Box::new(p)))
        }
        Cleared::Get(p) => fs
            .get(&p)
            .await
            .map_err(AppError::Gateway)?
            .map(Output::Document)
            .ok_or(AppError::NotFound(p)),
        Cleared::Query(q) => {
            let docs = if q.limit.is_none() {
                collect(fs, &q, None).await?
            } else {
                fs.query(&q, None)
                    .await
                    .map_err(|e| index_error(e, || required_index(&q)))?
            };
            Ok(Output::Documents {
                docs,
                select: q.select,
            })
        }
        Cleared::Resume(q, after) => Ok(Output::Documents {
            docs: collect(fs, &q, Some(&after)).await?,
            select: q.select,
        }),
        Cleared::Aggregate(a) => fs
            .aggregate(&a)
            .await
            .map(Output::Aggregate)
            .map_err(|e| index_error(e, || aggregate_advice(&a))),
        Cleared::Collections(parent) => fs
            .list_collections(parent.as_ref())
            .await
            .map(Output::Collections)
            .map_err(AppError::Gateway),
        Cleared::Indexes(c) => fs
            .list_indexes(&c)
            .await
            .map(Output::Indexes)
            .map_err(AppError::Gateway),
        Cleared::Databases => fs
            .list_databases()
            .await
            .map(Output::Databases)
            .map_err(AppError::Gateway),
        Cleared::Describe(collection, sample) => fs
            .query(
                &sample_query(Scope::Collection(collection.clone()), sample),
                None,
            )
            .await
            .map(|docs| Output::Described {
                collection,
                sample,
                shape: CollectionShape::of(&docs),
            })
            .map_err(AppError::Gateway),
    }
}

// The real write's error, so a preview shows its message and exits with its code.
#[must_use]
pub(crate) fn refused(path: &DocPath, r: Refusal) -> GatewayError {
    match r {
        Refusal::Missing => GatewayError::NotFound(path.clone()),
        Refusal::Exists => GatewayError::AlreadyExists(path.clone()),
        Refusal::Changed => GatewayError::PreconditionFailed(path.clone()),
    }
}

pub(crate) fn preview(
    target: DbTarget,
    w: &Write,
    current: Option<Document>,
) -> Result<Preview, AppError> {
    let outcome = match w.plan(current.as_ref()) {
        Ok(Plan { after, guarded }) => {
            let none = Fields::new();
            let before = current.as_ref().map_or(&none, |d| &d.data);
            let changes = diff(before, after.as_ref().unwrap_or(&none)).map_err(|e| {
                AppError::Gateway(GatewayError::Other(format!(
                    "cannot preview this write: {e}"
                )))
            })?;
            Ok(Planned { changes, guarded })
        }
        Err(refusal) => Err(refused(w.path(), refusal)),
    };
    Ok(Preview {
        target,
        path: w.path().clone(),
        read: current.map(|d| d.update_time),
        outcome,
    })
}

async fn collect<F: Firestore>(
    fs: &F,
    q: &Query,
    start: Option<&DocPath>,
) -> Result<Vec<Document>, AppError> {
    let mut docs = Vec::new();
    let ControlFlow::Continue(()) = scan_from(fs, q, start, Limit::PAGE, |page| {
        docs.extend(page);
        ControlFlow::<Infallible>::Continue(())
    })
    .await?;
    Ok(docs)
}

/// Reads the result of `q` page by page, until the last page or until `on_page` breaks.
pub async fn scan<F: Firestore, B>(
    fs: &F,
    q: &Query,
    page_size: Limit,
    on_page: impl FnMut(Vec<Document>) -> ControlFlow<B>,
) -> Result<ControlFlow<B>, AppError> {
    scan_from(fs, q, None, page_size, on_page).await
}

/// [`scan`] that, given `start`, begins after that document as if it had ended a page.
pub async fn scan_from<F: Firestore, B>(
    fs: &F,
    q: &Query,
    start: Option<&DocPath>,
    page_size: Limit,
    mut on_page: impl FnMut(Vec<Document>) -> ControlFlow<B>,
) -> Result<ControlFlow<B>, AppError> {
    let mut page = Query {
        order: q.scan_order(),
        select: q.scan_select(),
        limit: Some(page_size),
        ..q.clone()
    };
    // The fields to cut each document back to, when the order fields were fetched too.
    let selected = q.select.as_deref().filter(|_| page.select != q.select);
    let mut after = match start {
        Some(start) => {
            // Read whole, so `--select` cannot hide its order fields.
            let doc = fs
                .get(start)
                .await
                .map_err(AppError::Gateway)?
                .ok_or_else(|| AppError::NotFound(start.clone()))?;
            let cursor = Cursor::after(&doc, &page.order).ok_or_else(|| {
                AppError::Input(format!(
                    "{start} lacks a field the scan orders by, so the query never returns it"
                ))
            })?;
            Some(cursor)
        }
        None => None,
    };
    loop {
        let docs = fs
            .query(&page, after.as_ref())
            .await
            .map_err(|e| index_error(e, || required_index(q)))?;
        let full = usize::try_from(page_size.get()).is_ok_and(|size| docs.len() >= size);
        // Only a full page is followed by a call, so only then is a cursor needed.
        let next = docs.last().filter(|_| full).map(|last| {
            Cursor::after(last, &page.order).ok_or_else(|| {
                AppError::Gateway(GatewayError::Other(format!(
                    "cannot continue the scan after {}: it lacks an order field",
                    last.path
                )))
            })
        });
        let docs: Vec<Document> = match selected {
            Some(fields) => docs
                .into_iter()
                .map(|d| Document {
                    data: project(&d.data, fields),
                    ..d
                })
                .collect(),
            None => docs,
        };
        if !docs.is_empty()
            && let ControlFlow::Break(stop) = on_page(docs)
        {
            return Ok(ControlFlow::Break(stop));
        }
        let Some(next) = next else {
            return Ok(ControlFlow::Continue(()));
        };
        after = Some(next?);
        page.offset = 0;
    }
}

fn index_error(e: GatewayError, advice: impl FnOnce() -> Option<IndexAdvice>) -> AppError {
    if let GatewayError::MissingIndex { console_url } = e {
        AppError::MissingIndex {
            advice: advice(),
            console_url,
        }
    } else {
        AppError::Gateway(e)
    }
}

/// Only a plain `count` gets advice: `sum`/`avg` need an index that also covers the
/// aggregated field, which advice for the filter and order fields alone would omit, so those
/// get the console link only.
fn aggregate_advice(a: &AggregateQuery) -> Option<IndexAdvice> {
    a.aggregations
        .iter()
        .all(|aggregation| matches!(aggregation, Aggregation::Count))
        .then(|| required_index(&a.query))
        .flatten()
}
