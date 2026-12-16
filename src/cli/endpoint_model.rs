use crate::agent::ApiKey;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum EndpointModel {
    Settled,
    Choose { base_url: String, ids: Vec<String> },
}

pub(super) fn must_set_model(provider: &str, base_url: &str, ids: &[String]) -> String {
    let qualified: Vec<String> = ids.iter().map(|id| format!("{provider}/{id}")).collect();
    format!(
        "{base_url} serves {} models, so set `model` in config.json to one of them: {}",
        ids.len(),
        preview_ids(&qualified)
    )
}

pub(super) async fn adopt_endpoint_default_model(
    config: &mut crate::agent::Config,
) -> Result<EndpointModel, String> {
    if config.model.is_some() || config.endpoint.default_model.is_some() {
        return Ok(EndpointModel::Settled);
    }
    let base_url = config.endpoint.base_url.clone();
    let api_key = config.endpoint.resolve_key();
    if let ApiKey::Missing(env) = &api_key {
        return Err(super::wiring::no_api_key(env));
    }
    let listed = crate::agent::fetch_model_catalog(&base_url, api_key.value())
        .await
        .map_err(|e| format!("{base_url} did not say which models it serves: {e}"))?;
    match crate::agent::default_model_from_catalog(listed) {
        Ok(only) => {
            config.model = Some(only);
            Ok(EndpointModel::Settled)
        }
        Err(ids) if ids.is_empty() => {
            Err(format!("{base_url} serves no models; set `model` in config.json"))
        }
        Err(ids) => Ok(EndpointModel::Choose { base_url, ids }),
    }
}

fn preview_ids(ids: &[String]) -> String {
    const SHOWN: usize = 12;
    let head = ids.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
    if ids.len() > SHOWN {
        format!("{head}, … ({} more)", ids.len() - SHOWN)
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_many_model_endpoint_fails_naming_the_config_key_and_the_qualified_ids() {
        let err = must_set_model("gw", "https://gw.example/v1", &["a".into(), "b".into()]);
        assert!(err.contains("gw/a, gw/b") && err.contains("`model`"), "{err}");
    }
}
