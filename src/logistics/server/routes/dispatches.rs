//! Dispatch orders: creating one from godown stock, listing, and moving it
//! through its status lifecycle (with proof of delivery).

use super::common::*;
use crate::logistics::ai::pod_check::{self, PodVerdict};
use crate::logistics::customer::customer::Customer;
use crate::logistics::dispatch::challan::Challan;
use crate::logistics::dispatch::dispatch::{
    DispatchLineItemInput, DispatchOrder, DispatchStatus, ProofOfDeliveryInput, VehicleSource,
};
use crate::logistics::orgs::orgs::{EligibleVehicle, Organization};
use crate::logistics::upload::upload::UploadedFile;
use actix_web::{HttpResponse, Responder, get, post, put, web};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct DispatchRequestPayload {
    pub customer_id: Uuid,
    /// The stock lines this shipment carries. Must contain at least one item;
    /// a description may not be repeated.
    pub line_items: Vec<DispatchLineItemPayload>,
    /// `OWN` (default) picks a free vehicle from the org's fleet. `HIRED`
    /// reserves the stock and asks `vendor_id` for a truck: the dispatch
    /// starts `AWAITING_VEHICLE` until `PUT /api/vehicle-hires/{id}/assign`.
    #[serde(default)]
    pub vehicle_source: VehicleSource,
    /// Required when `vehicle_source` is `HIRED`: an active vendor of this org.
    #[serde(default)]
    pub vendor_id: Option<Uuid>,
    /// Own fleet only: dispatch on this vehicle instead of the nearest free
    /// one. It must belong to the org, have an active assigned driver, enough
    /// capacity and no open dispatch, and the customer must have a location,
    /// else `400`. Matched ignoring case and surrounding spaces. Omit it, or
    /// send it blank, to auto-select. Not allowed with `HIRED`.
    #[serde(default)]
    pub vehicle_registration_number: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct VehiclePreviewPayload {
    pub customer_id: Uuid,
    pub line_items: Vec<DispatchLineItemPayload>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct VehiclePreview {
    /// The vehicle a dispatch without an override would use (the nearest).
    pub suggested: EligibleVehicle,
    /// Every eligible vehicle, nearest first (includes the suggested one).
    pub eligible: Vec<EligibleVehicle>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct VehiclePreviewResponse {
    pub success: bool,
    pub message: String,
    pub data: Option<VehiclePreview>,
}

/// Body for `PUT /api/dispatches/{id}/line-items`: the dispatch's complete
/// new list of stock lines, replacing the current one.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct UpdateDispatchLineItemsPayload {
    pub line_items: Vec<DispatchLineItemPayload>,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct UpdateDispatchStatusPayload {
    pub status: DispatchStatus,
    /// Required when `status` is `DELIVERED`; rejected with `400` if
    /// missing. Ignored for every other status.
    #[serde(default)]
    pub proof_of_delivery: Option<ProofOfDeliveryPayload>,
    /// Only used when `status` is `RETURNED`: the godown that should receive
    /// the returned stock. Optional — the server falls back to a godown that
    /// already holds one of the returned items, or the org's first godown.
    #[serde(default)]
    pub return_to_godown_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct ProofOfDeliveryPayload {
    pub receiver_name: String,
    pub signature_or_photo_url: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct DispatchOrderResponse {
    pub success: bool,
    pub message: String,
    pub data: Option<DispatchOrder>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct DispatchOrderListResponse {
    pub success: bool,
    pub message: String,
    pub data: Option<Vec<DispatchOrder>>,
}

/// Load a dispatch by id and verify it belongs to `auth_org_id`, or build the
/// 403/404/500 response a handler should return early with.
pub(super) fn load_owned_dispatch(
    dispatch_id: Uuid,
    auth_org_id: Uuid,
) -> Result<DispatchOrder, HttpResponse> {
    match DispatchOrder::get_by_id(dispatch_id) {
        Ok(Some(dispatch)) if dispatch.org_id == auth_org_id => Ok(dispatch),
        Ok(Some(_)) => Err(HttpResponse::Forbidden().json(ApiResponse::<String> {
            success: false,
            message: "Access denied: dispatch belongs to a different organization".to_string(),
            data: None,
        })),
        Ok(None) => Err(HttpResponse::NotFound().json(ApiResponse::<String> {
            success: false,
            message: "Dispatch order not found".to_string(),
            data: None,
        })),
        Err(err) => Err(
            HttpResponse::InternalServerError().json(ApiResponse::<String> {
                success: false,
                message: format!("Failed to fetch dispatch: {}", err),
                data: None,
            }),
        ),
    }
}

#[utoipa::path(
    get,
    path = "/api/dispatches",
    tag = "Dispatch",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "List of dispatch orders for authenticated organization", body = DispatchOrderListResponse),
        (status = 401, description = "Unauthorized", body = EmptyResponse)
    )
)]
#[get("/dispatches")]
pub async fn list_dispatches(auth: AuthenticatedOrg) -> impl Responder {
    match DispatchOrder::list_by_org(auth.org_id) {
        Ok(orders) => HttpResponse::Ok().json(ApiResponse {
            success: true,
            message: format!("Retrieved {} dispatch orders", orders.len()),
            data: Some(orders),
        }),
        Err(err) => HttpResponse::InternalServerError().json(ApiResponse::<String> {
            success: false,
            message: format!("Failed to list dispatch orders: {}", err),
            data: None,
        }),
    }
}

/// The org with its real location, which vehicle distances are measured
/// from when a vehicle has no GPS fix.
fn load_org(org_id: Uuid) -> Result<Organization, HttpResponse> {
    match Organization::get_by_id(org_id) {
        Ok(Some(org)) => Ok(org),
        Ok(None) => Err(HttpResponse::NotFound().json(ApiResponse::<String> {
            success: false,
            message: "Organization not found".to_string(),
            data: None,
        })),
        Err(err) => Err(
            HttpResponse::InternalServerError().json(ApiResponse::<String> {
                success: false,
                message: format!("Failed to fetch organization: {}", err),
                data: None,
            }),
        ),
    }
}

#[utoipa::path(
    post,
    path = "/api/orgs/{id}/dispatch",
    tag = "Dispatch",
    security(("bearer_auth" = [])),
    params(("id" = Uuid, Path, description = "Organization UUID")),
    request_body = DispatchRequestPayload,
    responses(
        (status = 200, description = "Stock dispatched successfully", body = DispatchOrderResponse),
        (status = 400, description = "Dispatch request failed", body = EmptyResponse),
        (status = 403, description = "Forbidden", body = EmptyResponse),
        (status = 401, description = "Unauthorized", body = EmptyResponse)
    )
)]
#[post("/orgs/{id}/dispatch")]
pub async fn dispatch_stock(
    path: web::Path<Uuid>,
    payload: web::Json<DispatchRequestPayload>,
    auth: AuthenticatedOrg,
) -> impl Responder {
    if let Err(resp) = auth.require_role(&DISPATCH_ROLES) {
        return resp;
    }
    let org_id = path.into_inner();
    if org_id != auth.org_id {
        return HttpResponse::Forbidden().json(ApiResponse::<String> {
            success: false,
            message: "Access denied: you can only dispatch from your own organization".to_string(),
            data: None,
        });
    }

    let customer = match Customer::get_by_id(payload.customer_id) {
        Ok(Some(c)) if c.org_id == auth.org_id => c,
        Ok(Some(_)) => {
            return HttpResponse::BadRequest().json(ApiResponse::<String> {
                success: false,
                message: "Customer belongs to a different organization".to_string(),
                data: None,
            });
        }
        Ok(None) => {
            return HttpResponse::BadRequest().json(ApiResponse::<String> {
                success: false,
                message: "Customer not found".to_string(),
                data: None,
            });
        }
        Err(err) => {
            return HttpResponse::InternalServerError().json(ApiResponse::<String> {
                success: false,
                message: format!("Failed to fetch customer: {}", err),
                data: None,
            });
        }
    };

    let line_items: Vec<DispatchLineItemInput> = payload
        .line_items
        .iter()
        .map(|li| DispatchLineItemInput {
            stock_description: li.stock_description.clone(),
            requested_quantity: li.requested_quantity,
        })
        .collect();

    // A form that leaves the picker empty sends "": that means auto-select.
    let chosen_vehicle = payload
        .vehicle_registration_number
        .as_deref()
        .map(str::trim)
        .filter(|reg| !reg.is_empty());
    if payload.vehicle_source == VehicleSource::Hired && chosen_vehicle.is_some() {
        return HttpResponse::BadRequest().json(ApiResponse::<String> {
            success: false,
            message: "vehicle_registration_number cannot be set when vehicle_source is HIRED"
                .to_string(),
            data: None,
        });
    }

    let org = match load_org(org_id) {
        Ok(org) => org,
        Err(resp) => return resp,
    };

    let result = match (payload.vehicle_source, payload.vendor_id) {
        (VehicleSource::Own, _) => match chosen_vehicle {
            Some(reg) => org.dispatch_stock_on_vehicle(&customer, &line_items, reg),
            None => org.dispatch_stock_to_customer(&customer, &line_items),
        },
        (VehicleSource::Hired, Some(vendor_id)) => {
            org.dispatch_stock_on_hired_vehicle(&customer, &line_items, vendor_id)
        }
        (VehicleSource::Hired, None) => {
            return HttpResponse::BadRequest().json(ApiResponse::<String> {
                success: false,
                message: "vendor_id is required when vehicle_source is HIRED".to_string(),
                data: None,
            });
        }
    };

    match result {
        Ok(order) => {
            let message = if order.status == DispatchStatus::AwaitingVehicle {
                "Stock reserved; awaiting the hired vehicle"
            } else {
                "Stock dispatched successfully"
            };
            HttpResponse::Ok().json(ApiResponse {
                success: true,
                message: message.to_string(),
                data: Some(order),
            })
        }
        Err(err) => HttpResponse::BadRequest().json(ApiResponse::<String> {
            success: false,
            message: format!("Dispatch failed: {}", err),
            data: None,
        }),
    }
}

#[utoipa::path(
    post,
    path = "/api/orgs/{id}/dispatch/vehicle-preview",
    tag = "Dispatch",
    security(("bearer_auth" = [])),
    params(("id" = Uuid, Path, description = "Organization UUID")),
    request_body = VehiclePreviewPayload,
    responses(
        (status = 200, description = "Suggested vehicle and the other eligible ones, nearest first", body = VehiclePreviewResponse),
        (status = 400, description = "No vehicle qualifies, or the customer or stock is unusable", body = EmptyResponse),
        (status = 403, description = "Forbidden", body = EmptyResponse),
        (status = 401, description = "Unauthorized", body = EmptyResponse)
    )
)]
#[post("/orgs/{id}/dispatch/vehicle-preview")]
pub async fn preview_dispatch_vehicle(
    path: web::Path<Uuid>,
    payload: web::Json<VehiclePreviewPayload>,
    auth: AuthenticatedOrg,
) -> impl Responder {
    if let Err(resp) = auth.require_role(&DISPATCH_ROLES) {
        return resp;
    }
    let org_id = path.into_inner();
    if org_id != auth.org_id {
        return HttpResponse::Forbidden().json(ApiResponse::<String> {
            success: false,
            message: "Access denied: you can only dispatch from your own organization".to_string(),
            data: None,
        });
    }
    let bad = |message: String| {
        HttpResponse::BadRequest().json(ApiResponse::<String> {
            success: false,
            message,
            data: None,
        })
    };
    let customer = match Customer::get_by_id(payload.customer_id) {
        Ok(Some(c)) if c.org_id == auth.org_id => c,
        Ok(Some(_)) => return bad("Customer belongs to a different organization".to_string()),
        Ok(None) => return bad("Customer not found".to_string()),
        Err(err) => {
            return HttpResponse::InternalServerError().json(ApiResponse::<String> {
                success: false,
                message: format!("Failed to fetch customer: {}", err),
                data: None,
            });
        }
    };
    let line_items: Vec<DispatchLineItemInput> = payload
        .line_items
        .iter()
        .map(|li| DispatchLineItemInput {
            stock_description: li.stock_description.clone(),
            requested_quantity: li.requested_quantity,
        })
        .collect();
    let org = match load_org(org_id) {
        Ok(org) => org,
        Err(resp) => return resp,
    };
    match org.preview_vehicles(&customer, &line_items) {
        // preview_vehicles errors rather than return an empty list.
        Ok(eligible) => HttpResponse::Ok().json(ApiResponse {
            success: true,
            message: "Vehicle preview".to_string(),
            data: Some(VehiclePreview {
                suggested: eligible[0].clone(),
                eligible,
            }),
        }),
        Err(err) => bad(format!("Preview failed: {}", err)),
    }
}

#[utoipa::path(
    put,
    path = "/api/dispatches/{id}/status",
    tag = "Dispatch",
    security(("bearer_auth" = [])),
    params(("id" = Uuid, Path, description = "Dispatch order UUID")),
    request_body = UpdateDispatchStatusPayload,
    responses(
        (status = 200, description = "Dispatch status updated", body = DispatchOrderResponse),
        (status = 400, description = "Illegal transition for the dispatch's current status", body = EmptyResponse),
        (status = 403, description = "Forbidden", body = EmptyResponse),
        (status = 404, description = "Dispatch not found", body = EmptyResponse),
        (status = 401, description = "Unauthorized", body = EmptyResponse)
    )
)]
#[put("/dispatches/{id}/status")]
pub async fn update_dispatch_status(
    path: web::Path<Uuid>,
    payload: web::Json<UpdateDispatchStatusPayload>,
    auth: AuthenticatedOrg,
) -> impl Responder {
    if let Err(resp) = auth.require_role(&DISPATCH_ROLES) {
        return resp;
    }
    let mut dispatch = match load_owned_dispatch(path.into_inner(), auth.org_id) {
        Ok(d) => d,
        Err(resp) => return resp,
    };

    let proof = payload
        .proof_of_delivery
        .as_ref()
        .map(|p| ProofOfDeliveryInput {
            receiver_name: p.receiver_name.clone(),
            signature_or_photo_url: p.signature_or_photo_url.clone(),
        });

    // Vision check on an uploaded proof photo before marking DELIVERED. Only
    // runs for a legal transition, so an illegal one gets the state-machine
    // error below without a paid API call. Fails open: only a clear "not a
    // signature/photo" verdict blocks the delivery; a check that couldn't run
    // is logged.
    if payload.status == DispatchStatus::Delivered
        && dispatch.status.can_transition_to(DispatchStatus::Delivered)
        && let Some(file) = proof
            .as_ref()
            .and_then(|p| pod_check::upload_id_from_url(&p.signature_or_photo_url))
            .and_then(|id| UploadedFile::get_by_id(id).ok().flatten())
        && file.org_id == auth.org_id
    {
        match pod_check::check_upload(&file).await {
            Ok(PodVerdict::NotProof) => {
                return HttpResponse::BadRequest().json(ApiResponse::<String> {
                    success: false,
                    message: "Status update failed: the proof-of-delivery file doesn't look \
                        like a signature or a photo of the delivered goods; upload a clearer one"
                        .to_string(),
                    data: None,
                });
            }
            Ok(PodVerdict::Plausible) => {}
            Err(err) => eprintln!(
                "proof-of-delivery check skipped for upload {} (dispatch {}): {err}",
                file.id, dispatch.id
            ),
        }
    }

    match dispatch.transition_to(payload.status, proof, payload.return_to_godown_id) {
        Ok(()) => HttpResponse::Ok().json(ApiResponse {
            success: true,
            message: format!("Dispatch status updated to {}", dispatch.status),
            data: Some(dispatch),
        }),
        Err(err) => HttpResponse::BadRequest().json(ApiResponse::<String> {
            success: false,
            message: format!("Status update failed: {}", err),
            data: None,
        }),
    }
}

#[utoipa::path(
    put,
    path = "/api/dispatches/{id}/line-items",
    tag = "Dispatch",
    security(("bearer_auth" = [])),
    params(("id" = Uuid, Path, description = "Dispatch order UUID")),
    request_body = UpdateDispatchLineItemsPayload,
    responses(
        (status = 200, description = "Line items replaced; the old quantities went back into stock and the new ones were drawn", body = DispatchOrderResponse),
        (status = 400, description = "Not editable (loaded or later, or a trip stop), not enough stock, or the new load doesn't fit the vehicle", body = EmptyResponse),
        (status = 403, description = "Forbidden", body = EmptyResponse),
        (status = 404, description = "Dispatch not found", body = EmptyResponse),
        (status = 401, description = "Unauthorized", body = EmptyResponse)
    )
)]
#[put("/dispatches/{id}/line-items")]
pub async fn update_dispatch_line_items(
    path: web::Path<Uuid>,
    payload: web::Json<UpdateDispatchLineItemsPayload>,
    auth: AuthenticatedOrg,
) -> impl Responder {
    if let Err(resp) = auth.require_role(&DISPATCH_ROLES) {
        return resp;
    }
    let mut dispatch = match load_owned_dispatch(path.into_inner(), auth.org_id) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let org = Organization {
        id: auth.org_id,
        name: String::new(),
        address: String::new(),
        vehicles: Vec::new(),
        godowns: Vec::new(),
        location: None,
        gstin: None,
    };
    let line_items: Vec<DispatchLineItemInput> = payload
        .line_items
        .iter()
        .map(|li| DispatchLineItemInput {
            stock_description: li.stock_description.clone(),
            requested_quantity: li.requested_quantity,
        })
        .collect();

    match org.edit_dispatch_line_items(&mut dispatch, &line_items) {
        Ok(()) => HttpResponse::Ok().json(ApiResponse {
            success: true,
            message: "Dispatch line items updated".to_string(),
            data: Some(dispatch),
        }),
        Err(err) => HttpResponse::BadRequest().json(ApiResponse::<String> {
            success: false,
            message: format!("Line item update failed: {}", err),
            data: None,
        }),
    }
}

/// A PDF file, for OpenAPI: a binary string rather than an array of bytes.
#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
pub struct PdfDocument(pub Vec<u8>);

#[utoipa::path(
    get,
    path = "/api/dispatches/{id}/challan.pdf",
    tag = "Dispatch",
    security(("bearer_auth" = [])),
    params(("id" = Uuid, Path, description = "Dispatch order UUID")),
    responses(
        (status = 200, description = "Printable delivery challan / lorry receipt as an A4 PDF", content_type = "application/pdf", body = PdfDocument),
        (status = 403, description = "Forbidden", body = EmptyResponse),
        (status = 404, description = "Dispatch not found", body = EmptyResponse),
        (status = 401, description = "Unauthorized", body = EmptyResponse)
    )
)]
#[get("/dispatches/{id}/challan.pdf")]
pub async fn dispatch_challan_pdf(path: web::Path<Uuid>, auth: AuthenticatedOrg) -> impl Responder {
    let dispatch = match load_owned_dispatch(path.into_inner(), auth.org_id) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    match Challan::for_dispatch(&dispatch) {
        Ok(challan) => HttpResponse::Ok()
            .content_type("application/pdf")
            .insert_header((
                "Content-Disposition",
                format!("inline; filename=\"{}\"", challan.file_name()),
            ))
            .body(challan.render_pdf()),
        Err(err) => HttpResponse::InternalServerError().json(ApiResponse::<String> {
            success: false,
            message: format!("Failed to build challan: {}", err),
            data: None,
        }),
    }
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct UpdateEwayBillPayload {
    /// The 12-digit e-way bill number. `null` or empty clears it.
    pub eway_bill_no: Option<String>,
}

#[utoipa::path(
    put,
    path = "/api/dispatches/{id}/eway-bill",
    tag = "Dispatch",
    security(("bearer_auth" = [])),
    params(("id" = Uuid, Path, description = "Dispatch order UUID")),
    request_body = UpdateEwayBillPayload,
    responses(
        (status = 200, description = "E-way bill number saved", body = DispatchOrderResponse),
        (status = 400, description = "Malformed number, or the dispatch is already delivered", body = EmptyResponse),
        (status = 403, description = "Forbidden", body = EmptyResponse),
        (status = 404, description = "Dispatch not found", body = EmptyResponse),
        (status = 401, description = "Unauthorized", body = EmptyResponse)
    )
)]
#[put("/dispatches/{id}/eway-bill")]
pub async fn update_dispatch_eway_bill(
    path: web::Path<Uuid>,
    payload: web::Json<UpdateEwayBillPayload>,
    auth: AuthenticatedOrg,
) -> impl Responder {
    if let Err(resp) = auth.require_role(&DISPATCH_ROLES) {
        return resp;
    }
    let mut dispatch = match load_owned_dispatch(path.into_inner(), auth.org_id) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    // `set_eway_bill_no` rejects a delivered dispatch and a malformed number
    // before touching the database, so any error it returns that isn't a
    // database failure is the caller's to fix.
    let invalid = dispatch.status == DispatchStatus::Delivered
        || crate::logistics::gst::normalize_eway_bill_no(payload.eway_bill_no.clone()).is_err();
    match dispatch.set_eway_bill_no(payload.eway_bill_no.clone()) {
        Ok(()) => HttpResponse::Ok().json(ApiResponse {
            success: true,
            message: "E-way bill number saved".to_string(),
            data: Some(dispatch),
        }),
        Err(err) if invalid => HttpResponse::BadRequest().json(ApiResponse::<String> {
            success: false,
            message: err.to_string(),
            data: None,
        }),
        Err(err) => HttpResponse::InternalServerError().json(ApiResponse::<String> {
            success: false,
            message: format!("Failed to save e-way bill number: {}", err),
            data: None,
        }),
    }
}
