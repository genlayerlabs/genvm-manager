local lib = require("lib-genvm")
local web = require("lib-web")

local STATUS_INSUFFICIENT_STORAGE = 507

local function status_is_good(status)
	return status >= 200 and status < 300 or status == 304
end

-- The sidecar was unreachable or answered with a 5xx. Anything else, such as a
-- page over the size limit or a rejected query, would fail the same way on
-- another one, and a timeout would cost a second full client timeout
local function is_retryable_sidecar_failure(err)
	if err == nil or err.ctx.timed_out then
		return false
	end
	for _, cause in ipairs(err.causes) do
		if cause == "SENDING_REQUEST" then
			return true
		end
		if cause == "STATUS_NOT_OK" then
			return (tonumber(err.ctx.status) or 0) >= 500
		end
	end
	return false
end

function Render(ctx, payload)
	---@cast payload WebRenderPayload
	web.check_url(payload.url)

	local url_params = "?url="
		.. lib.rs.url_encode(payload.url)
		.. "&mode="
		.. payload.mode
		.. "&waitAfterLoaded="
		.. tostring(payload.wait_after_loaded or 0)
	-- Lets the webdriver refuse an oversized page before materializing it
	if payload.size_limit then
		url_params = url_params .. "&maxResponseBytes=" .. string.format("%d", payload.size_limit)
	end

	-- This hop goes to *our own* webdriver sidecar, never to the contract's URL,
	-- so the extent of this `pcall` is exactly the trust boundary: everything it
	-- can catch is this node's environment failing, and nothing it catches is an
	-- observation about the page.
	--
	-- The `pcall` does NOT soften the failure -- it labels it. A sidecar we
	-- cannot reach or that answers badly means we have no observation to report,
	-- so the error stays fatal and this validator abstains (Timeout) rather than
	-- voting on a result it never computed. Contrast `Request` below, whose URL
	-- is contract-controlled: a failure there IS an observation, so it is
	-- lowered to non-fatal. The page's own outcome likewise arrives as a `200`
	-- plus a `resulting-status` header and is handled further down, non-fatally.
	--
	-- A sidecar failure is retried once, on the next configured sidecar, so a
	-- single one being restarted costs no render.
	local function render_on(host)
		return pcall(lib.rs.request, ctx, {
			method = "GET",
			url = host.url .. "/render" .. url_params,
			headers = host.headers,
			error_on_status = true,
			response_body_max_size = payload.size_limit,
			unfiltered = true,
		})
	end

	local hosts = web.rs.webdrivers
	local first = math.floor(lib.rs.random_float() * #hosts) + 1
	local success, result = render_on(hosts[first])

	local failure = not success and lib.rs.as_user_error(result) or nil
	if is_retryable_sidecar_failure(failure) then
		local next_host = hosts[first % #hosts + 1]
		lib.log {
			level = "warning",
			audience = "operator",
			message = "webdriver failed, retrying on the next one",
			host = hosts[first].url,
			next_host = next_host.url,
			error = failure,
		}
		success, result = render_on(next_host)
	end

	if not success then
		-- Over the contract's size limit is a property of the page. Reported
		-- exactly as the webdriver reports a page it refused for size, so which of
		-- the two noticed first does not reach the contract. Only a sidecar that
		-- answered `200` was sending a page; an oversized error page is still its
		-- own failure. A failed page keeps its own status: its partial body is
		-- not deterministic, so the limit message stands in for it
		local err = lib.rs.as_user_error(result)
		local page_status = err ~= nil
			and err.ctx.body_limit_exceeded
			and err.ctx.status == 200
			and tonumber(err.ctx.headers["resulting-status"])
		if page_status then
			lib.rs.user_error {
				causes = { "WEBPAGE_LOAD_FAILED" },
				fatal = false,
				ctx = {
					url = payload.url,
					status = status_is_good(page_status) and STATUS_INSUFFICIENT_STORAGE or page_status,
					body = "Rendered response exceeds limit " .. string.format("%d", payload.size_limit),
				},
			}
		end
		web.reraise_as_webdriver_unavailable(result)
	end

	lib.log {
		level = "debug",
		message = "web render result",
		result = result,
	}

	local status = tonumber(result.headers["resulting-status"])

	if not status_is_good(status) then
		lib.rs.user_error {
			causes = { "WEBPAGE_LOAD_FAILED" },
			fatal = false,
			ctx = {
				url = payload.url,
				status = status,
				body = result.body,
			},
		}
	end

	if payload.mode == "screenshot" then
		return {
			image = result.body,
		}
	else
		return {
			text = result.body,
		}
	end
end

function Request(ctx, payload)
	---@cast payload WebRequestPayload

	-- `check_url` returns true when the host is in `always_allow_hosts`; such
	-- hosts are sent through the unfiltered client. Everything else goes through
	-- the SSRF-guarded client, whose resolver drops non-globally-routable
	-- addresses. The hostname is kept in the URL either way (rewriting it to an
	-- IP would break TLS SNI / cert verification and is what broke HTTPS).
	local allowlisted = web.check_url(payload.url)

	local success, result = pcall(lib.rs.request, ctx, {
		method = payload.method,
		url = payload.url,
		headers = payload.headers,
		body = payload.body,
		sign = payload.sign,
		response_body_max_size = payload.size_limit,
		unfiltered = allowlisted,
	})

	if success then
		return result
	end

	lib.reraise_with_fatality(result, false)
end

function WebSocketConnect(ctx, payload)
	---@cast payload WebSocketConnectPayload

	local allowlisted = web.check_url(payload.url, web.allowed_websocket_schemas)

	local success, result = pcall(web.rs.websocket_connect, ctx, {
		url = payload.url,
		headers = payload.headers,
		protocols = payload.protocols,
		unfiltered = allowlisted,
	})

	if success then
		return result
	end

	lib.reraise_with_fatality(result, false)
end
