local lib = require("lib-genvm")

local function host_data()
	return {
		custom_plugin_data = {
			plugin_config = { api_key_env_var = "SECRET", model = "visible-model" },
		},
		headers = { Authorization = "Bearer SECRET", ["X-Api-Key"] = "SECRET", ["Proxy-AuthoriZation"] = "SECRET" },
		max_tokens = 77,
	}
end

--- the error propagates to the caller, as it does from a real module script
function TestUserError(fatal)
	lib.rs.user_error {
		causes = { "NO_PROVIDER_FOR_PROMPT" },
		fatal = fatal,
		ctx = { host_data = host_data() },
	}
end

function TestLog()
	lib.log {
		level = "info",
		message = "hello",
		host_data = host_data(),
	}
end
