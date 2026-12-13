use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result, bail};
use chrono_tz::Tz;
use lmspec::{
    academic::v1::{academic_service_client::AcademicServiceClient, *},
    classroom::v1::{classroom_service_client::ClassroomServiceClient, *},
    common::v1::{PageRequest, ResourceRef},
    provider::v1::{provider_service_client::ProviderServiceClient, *},
    tasks::v1::{task_service_client::TaskServiceClient, *},
};
use tonic::{
    Request,
    metadata::{Ascii, MetadataValue},
    transport::{Channel, Endpoint},
};

const CLASSROOM: &str = "lmspec.classroom.v1.ClassroomService";
const ACADEMIC: &str = "lmspec.academic.v1.AcademicService";
const TASKS: &str = "lmspec.tasks.v1.TaskService";

#[derive(Clone, Default)]
pub struct Capabilities(Vec<MethodCapability>);

impl Capabilities {
    fn method(&self, service: &str, name: &str) -> Option<&MethodCapability> {
        self.0
            .iter()
            .find(|m| m.method == format!("{service}/{name}"))
            .filter(|m| {
                matches!(m.support(), SupportLevel::Partial | SupportLevel::Full)
                    && m.authorization() != AuthorizationStatus::Denied
            })
    }

    pub fn assignment_detail(&self) -> bool {
        self.method(CLASSROOM, "GetAssignment").is_some()
    }
    pub fn progress(&self) -> bool {
        self.method(CLASSROOM, "UpdateStudentProgress").is_some()
    }
    pub fn tasks(&self) -> bool {
        self.method(TASKS, "ListPersonalTasks").is_some()
    }
    pub fn task_create(&self) -> bool {
        self.tasks() && self.task_field("CreatePersonalTask", "title")
    }
    pub fn task_update(&self) -> bool {
        self.tasks()
            && (self.task_field("UpdatePersonalTask", "title")
                || self.task_field("UpdatePersonalTask", "due_at"))
    }
    pub fn task_delete(&self) -> bool {
        self.tasks() && self.method(TASKS, "DeletePersonalTask").is_some()
    }

    pub fn task_field(&self, method: &str, field: &str) -> bool {
        self.method(TASKS, method)
            .and_then(|m| m.writable_fields.as_ref())
            .is_some_and(|mask| mask.paths.iter().any(|path| path == field || path == "*"))
    }
}

pub struct Snapshot {
    pub capabilities: Capabilities,
    pub zone: Tz,
    pub sections: Vec<Section>,
    pub assignments: Vec<Assignment>,
    pub progress: Vec<StudentAssignment>,
    pub tasks: Vec<PersonalTask>,
}

pub struct Api {
    channel: Channel,
    authorization: Option<MetadataValue<Ascii>>,
}

macro_rules! read_all {
    ($api:expr, $client:ident, $rpc:ident, $field:ident, $request:ident $(, $name:ident: $value:expr)*) => {{
        let mut rows = Vec::new();
        let mut page_token = None;
        let mut seen = HashSet::new();
        loop {
            let input = $request {
                page: Some(PageRequest { page_token, page_size: None }),
                $($name: $value,)*
                ..Default::default()
            };
            let response = $client.$rpc($api.request(input)).await?.into_inner();
            rows.extend(response.$field);
            page_token = response.page.and_then(|page| page.next_page_token);
            match page_token.as_ref() {
                None => break,
                Some(token) if !seen.insert(token.clone()) => {
                    bail!("Corvus returned a repeated page token")
                }
                Some(_) => {}
            }
        }
        rows
    }};
}

impl Api {
    pub async fn connect(endpoint: &str, token: Option<&str>) -> Result<Self> {
        let url = url::Url::parse(endpoint).context("Invalid KESTREL_ENDPOINT")?;
        let loopback = match url.host() {
            Some(url::Host::Ipv4(address)) => address.is_loopback(),
            Some(url::Host::Ipv6(address)) => address.is_loopback(),
            Some(url::Host::Domain(name)) => name == "localhost",
            None => false,
        };
        if !loopback
            || url.scheme() != "http"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            bail!("KESTREL_ENDPOINT must be an HTTP loopback address for Corvus");
        }
        let authorization = token
            .map(|token| {
                let mut value: MetadataValue<Ascii> = format!("Bearer {token}")
                    .parse()
                    .map_err(|_| anyhow::anyhow!("Invalid CORVUS_GRPC_TOKEN"))?;
                value.set_sensitive(true);
                Ok::<_, anyhow::Error>(value)
            })
            .transpose()?;
        let channel = Endpoint::from_shared(endpoint.to_owned())?
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(30))
            .connect()
            .await
            .context("Could not connect to Corvus")?;
        Ok(Self {
            channel,
            authorization,
        })
    }

    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        if let Some(token) = &self.authorization {
            request
                .metadata_mut()
                .insert("authorization", token.clone());
        }
        request
    }

    pub async fn snapshot(&self) -> Result<Snapshot> {
        let mut provider = ProviderServiceClient::new(self.channel.clone());
        let capabilities = Capabilities(
            provider
                .get_capabilities(self.request(GetCapabilitiesRequest::default()))
                .await?
                .into_inner()
                .capabilities
                .map(|c| c.methods)
                .unwrap_or_default(),
        );
        let zone = provider
            .get_connection_info(self.request(GetConnectionInfoRequest {}))
            .await?
            .into_inner()
            .connection
            .and_then(|c| c.instance)
            .and_then(|i| i.timezone)
            .and_then(|z| z.parse().ok())
            .unwrap_or(chrono_tz::UTC);
        let mut academic = AcademicServiceClient::new(self.channel.clone());
        let mut classroom = ClassroomServiceClient::new(self.channel.clone());
        let mut task_client = TaskServiceClient::new(self.channel.clone());

        let sections = if capabilities.method(ACADEMIC, "ListSections").is_some() {
            read_all!(self, academic, list_sections, sections, ListSectionsRequest)
        } else {
            Vec::new()
        };
        let assignments = if capabilities.method(CLASSROOM, "ListAssignments").is_some() {
            read_all!(
                self,
                classroom,
                list_assignments,
                assignments,
                ListAssignmentsRequest
            )
        } else {
            Vec::new()
        };
        let progress = if capabilities
            .method(CLASSROOM, "ListStudentAssignments")
            .is_some()
            && capabilities.method(ACADEMIC, "GetCurrentUser").is_some()
        {
            let student = academic
                .get_current_user(self.request(GetCurrentUserRequest {}))
                .await?
                .into_inner()
                .user
                .and_then(|u| u.metadata)
                .and_then(|m| m.r#ref)
                .context("Corvus returned no current user identity")?;
            read_all!(
                self,
                classroom,
                list_student_assignments,
                student_assignments,
                ListStudentAssignmentsRequest,
                student: Some(student.clone())
            )
        } else {
            Vec::new()
        };
        let tasks = if capabilities.tasks() {
            read_all!(
                self,
                task_client,
                list_personal_tasks,
                personal_tasks,
                ListPersonalTasksRequest
            )
        } else {
            Vec::new()
        };
        Ok(Snapshot {
            capabilities,
            zone,
            sections,
            assignments,
            progress,
            tasks,
        })
    }

    pub async fn assignment(&self, reference: ResourceRef) -> Result<Assignment> {
        ClassroomServiceClient::new(self.channel.clone())
            .get_assignment(self.request(GetAssignmentRequest {
                r#ref: Some(reference),
            }))
            .await?
            .into_inner()
            .assignment
            .context("Corvus returned no assignment")
    }

    pub async fn update_progress(
        &self,
        reference: ResourceRef,
        progress: ProgressStatus,
    ) -> Result<StudentAssignment> {
        ClassroomServiceClient::new(self.channel.clone())
            .update_student_progress(self.request(UpdateStudentProgressRequest {
                r#ref: Some(reference),
                progress: progress as i32,
                ..Default::default()
            }))
            .await?
            .into_inner()
            .student_assignment
            .context("Corvus returned no student assignment")
    }

    pub async fn save_task(&self, task: PersonalTask, mask: Vec<String>) -> Result<()> {
        let mut client = TaskServiceClient::new(self.channel.clone());
        if task.metadata.is_some() {
            client
                .update_personal_task(self.request(UpdatePersonalTaskRequest {
                    personal_task: Some(task),
                    update_mask: Some(prost_types::FieldMask { paths: mask }),
                    ..Default::default()
                }))
                .await?;
        } else {
            client
                .create_personal_task(self.request(CreatePersonalTaskRequest {
                    personal_task: Some(task),
                    request_id: None,
                }))
                .await?;
        }
        Ok(())
    }

    pub async fn delete_task(&self, reference: ResourceRef) -> Result<()> {
        TaskServiceClient::new(self.channel.clone())
            .delete_personal_task(self.request(DeletePersonalTaskRequest {
                r#ref: Some(reference),
                ..Default::default()
            }))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_controls_require_capability_and_writable_fields() {
        let method =
            |name: &str, authorization: AuthorizationStatus, fields: &[&str]| MethodCapability {
                method: format!("{TASKS}/{name}"),
                support: SupportLevel::Partial as i32,
                authorization: authorization as i32,
                writable_fields: Some(prost_types::FieldMask {
                    paths: fields.iter().map(|field| (*field).into()).collect(),
                }),
                ..Default::default()
            };
        let caps = Capabilities(vec![
            method("ListPersonalTasks", AuthorizationStatus::Allowed, &[]),
            method(
                "CreatePersonalTask",
                AuthorizationStatus::Allowed,
                &["title", "due_at"],
            ),
            method(
                "UpdatePersonalTask",
                AuthorizationStatus::Denied,
                &["title"],
            ),
            method("DeletePersonalTask", AuthorizationStatus::Conditional, &[]),
        ]);
        assert!(caps.tasks());
        assert!(caps.task_create());
        assert!(!caps.task_update());
        assert!(caps.task_delete());
        assert!(!caps.progress());
    }

    #[tokio::test]
    async fn non_loopback_endpoint_is_rejected_before_connecting() {
        let error = Api::connect("http://example.invalid:50051", Some("synthetic token"))
            .await
            .err()
            .expect("a non-loopback endpoint should be refused");
        assert!(error.to_string().contains("loopback"));
    }
}
