# Working with files in Open WebUI through `hsr`

English | [Русский](README.md)

Every Open WebUI user gets their own `hsr` container with the built-in RustPython and their own workspace. Tested with Open WebUI 0.12.5, Docker 29 and a real model provider.

The function and the broker talk to each user in the language of their Open WebUI interface: Russian with a Russian interface, otherwise English. Requests through the API do not name a language and get Russian messages. To use one language for everybody, set `language` to `en` or `ru` in the settings of the function (**Admin Panel → Functions → gear icon**). The setting does not affect the answers of the model.

The model's reasoning between its steps is not shown. To show it as a folded block, turn on `show_reasoning` in the function settings (**Admin Panel → Functions**).

```
Open WebUI ─ pipe.py ─► broker.py ─► the user's hsr container ─► /workspace volume
                            ▲                    │
      model provider ◄──────┴─── model requests ─┘
```

- **`pipe.py`** is an Open WebUI function that appears in the model list. It passes attachments and the question to the broker and returns the answer with links to the files that were created or changed.
- **`broker.py`** starts and removes containers, keeps the provider key and adds it to model requests. The key never gets into the containers.
- **`loader.js`** is a script for the Open WebUI page: files for hsr are stored without RAG processing.
- **`compose.hsr.yaml`** adds the broker to your existing `docker-compose.yml`.

## Installation

You need Docker 28 or later, Docker Compose, and Open WebUI started with `docker compose`. Run all commands in the directory with the `docker-compose.yml` of Open WebUI.

**1. Copy the files.** Take this directory from the repository and put it next to that file under the name `hsr`:

```bash
git clone --depth 1 https://github.com/tsrman/hermes-rs.git /tmp/hermes-rs
cp -r /tmp/hermes-rs/deploy/openwebui ./hsr
```

The result should look like this:

```
docker-compose.yml
.env
hsr/
├── compose.hsr.yaml   adds the broker and loader.js
├── loader.js          not uploaded to Open WebUI, see "File processing for RAG"
├── pipe.py            the only file that you paste in the admin panel (step 4)
└── …
```

The Open WebUI service in `docker-compose.yml` must be called `open-webui`. If its name is different, change it in `hsr/compose.hsr.yaml`.

**2. Add the settings to `.env`** next to `docker-compose.yml`:

```bash
HSR_BROKER_SECRET=      # output of: openssl rand -hex 32
HSR_UPSTREAM_BASE_URL=  # OpenAI-compatible address ending in /v1
HSR_UPSTREAM_API_KEY=
HSR_UPSTREAM_MODEL=     # a model with tool calling; for scans and pictures it must accept images too
# HSR_UPSTREAM_CA_FILE=./corp-ca.pem   # if the API server has a certificate of a private CA

# Optional: transcription of audio and video, see "Audio and video"
# HSR_STT_BASE_URL=
# HSR_STT_API_KEY=
# HSR_STT_MODEL=
```

The other settings are described in "Settings".

**3. Start it.** The Open WebUI container will be recreated, so warn your users:

```bash
docker compose -f docker-compose.yml -f hsr/compose.hsr.yaml up -d
docker compose -f docker-compose.yml -f hsr/compose.hsr.yaml logs -f hsr-broker
```

Wait for the line `ready` in the log. The first start takes longer because the images are downloaded. From now on always pass both `-f` files, otherwise Open WebUI starts without the broker.

**4. Add the function.** In Open WebUI, open **Admin Panel → Functions → New Function**. Paste the contents of `hsr/pipe.py`, set the ID to `hsr_files`, save and enable the function. The ID `hsr` works too; add any other ID to `MODELS` in `hsr/loader.js` and restart Open WebUI. You can find the ID in the model list of a chat: hover over the name and it appears in brackets.

**5. Configure the model.** In **Admin Panel → Settings → Models**, open the model that has appeared:

- give access to the group that needs it;
- turn off the **File Context** capability, otherwise Open WebUI also searches the attachments and spends requests on that.

**6. Choose a model for service tasks.** In **Admin Panel → Settings → Interface**, select an ordinary model: the sandbox does not create chat titles and tags.

**7. Check it.** Open a regular (not temporary) chat with the new model, attach a small file and ask: "Turn this file into an Excel spreadsheet". The answer should contain a link to the finished file. Then send `/files`: the list should show the attachment and the result.

### Image versions

By default the sandboxes use `latest-embedded` and the broker uses `latest-broker`. To pin a version, set the same one for both in `.env`:

```bash
HSR_IMAGE=ghcr.io/tsrman/hermes-rs:X.Y.Z-embedded
HSR_BROKER_IMAGE=ghcr.io/tsrman/hermes-rs:X.Y.Z-broker
```

To build the images yourself: for the broker run `up -d --build` instead of `up -d`; for `hsr` run this in the root of the repository and then set `HSR_IMAGE=hermes-rs:embedded`:

```bash
docker build --build-arg HSR_FEATURES=embedded-python -t hermes-rs:embedded .
```

## Updating

Update everything together: the images, the files in `hsr` and the function. The restart interrupts requests that are running; users' files are kept.

1. If you changed files in `hsr`, save your changes. Then replace the files with the new ones:

   ```bash
   rm -rf /tmp/hermes-rs && git clone --depth 1 https://github.com/tsrman/hermes-rs.git /tmp/hermes-rs
   cp /tmp/hermes-rs/deploy/openwebui/* ./hsr/
   ```
2. Download the images and recreate the containers. If the version is pinned in `.env`, change it there first and use your tag in the first command:

   ```bash
   docker pull ghcr.io/tsrman/hermes-rs:latest-embedded
   docker compose -f docker-compose.yml -f hsr/compose.hsr.yaml pull hsr-broker
   docker compose -f docker-compose.yml -f hsr/compose.hsr.yaml up -d
   docker compose -f docker-compose.yml -f hsr/compose.hsr.yaml restart open-webui
   ```

   The last command is needed if `loader.js` has changed: Open WebUI reads it only at startup.
3. In **Admin Panel → Functions**, open the function, replace its code with the contents of the new `hsr/pipe.py` and save.

## How to use it

Attach a file and describe the task. Files are kept between chats. Commands in the chat:

- `/files` lists the files and the space used;
- `/get path` gives a link to a file;
- `/delete path` deletes a file, or a folder with everything in it;
- `/clear` deletes all your files. It first shows how many there are and deletes them only after `/clear yes`.

`/files` and `/delete` accept a mask instead of a path. `/delete` deletes at once and for good, so look at the same mask with `/files` first.

| Mask | What it selects |
|---|---|
| `*.pdf` | PDF files at the top of the workspace |
| `uploads/*` | all attachments |
| `**/*.pdf` | PDF files in all folders |
| `report-?.xlsx` | `report-1.xlsx`, but not `report-10.xlsx` |
| `tmp*/` | whole folders whose names start with `tmp` (`/files` shows the files in them) |

Masks are case-sensitive. A mask without `/` at the end selects files only. These commands need both the new broker and the new `pipe.py`.

A user can have one request running at a time.

**Questions from the model.** If the work needs a decision from the user, the model can ask for it in a form above the input field: the user picks an option or writes their own. After the answer the same work goes on from where it stopped, and the question and the answer stay in the chat. The user has 4 minutes to answer; this time does not count towards `HSR_STALL_SECONDS` and `HSR_RUN_SECONDS`. If the form is closed or left unanswered, the model goes on without an answer. Requests through the API have nowhere to show the form, so the model goes on by itself at once. This needs both the new broker and the new `pipe.py`.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `HSR_MAX_CONTAINERS` | 30 | sandboxes at the same time; idle ones are removed to make room |
| `HSR_IDLE_SECONDS` | 900 | idle time in seconds after which a container is removed (the files stay) |
| `HSR_CLEANUP_SECONDS` | 0 | how often, in seconds, to look for lost `hsr` containers and remove them, for example 300; 0 means never. See "Lost containers" |
| `HSR_CLEANUP_INSTANCES` | — | former values of `HSR_INSTANCE`, separated by commas: their containers are removed too |
| `HSR_STALL_SECONDS` | 900 | seconds without any progress after which a request is stopped. The count starts again whenever the model answers or a tool works |
| `HSR_RUN_SECONDS` | 14400 | total time limit of one request, in case it loops |
| `HSR_MAX_MODEL_CALLS_PER_RUN` | 200 | model calls per request, up to 90% of them are steps of the work itself; every page of a scan is a separate call |
| `HSR_MEMORY_MB`, `HSR_CPUS`, `HSR_PIDS` | 512, 1, 128 | resources of one container |
| `HSR_WORKSPACE_MB` | 1024 | size of a user's workspace |
| `HSR_MAX_FILE_MB` | 100 | size of one file |
| `HSR_SUBNET_POOL` | `10.213.0.0/16` | subnets for the sandboxes, a /29 for each; they must not overlap with yours |
| `HSR_RUNTIME` | — | for example `runsc`, if gVisor is installed on the host |
| `HSR_UPSTREAM_CA_FILE` | — | file with a private CA for the HTTPS address of the provider, see below |
| `HSR_STT_BASE_URL`, `HSR_STT_MODEL`, `HSR_STT_API_KEY`, `HSR_STT_CA_FILE` | — | transcription server, see "Audio and video" |
| `HSR_LANGFUSE_BASE_URL` and the other `HSR_LANGFUSE_…` | — | traces of the agent's work, see "Traces in Langfuse" |
| `HSR_UPSTREAM_CONTEXT_LENGTH` | — | context size, if `hsr` does not know the model |

Plan the memory of the host with a margin: `HSR_MAX_CONTAINERS × HSR_MEMORY_MB`.

### Lost containers

At startup the broker always removes the `hsr` containers and networks left by an earlier run with the same `HSR_INSTANCE`. With `HSR_CLEANUP_SECONDS` it repeats this check in the background, which also removes containers that got lost during work, for example when Docker did not answer a removal. Containers that the broker is using and users' files are not touched. Every removal is logged as `leftover.removed`.

- If you changed `HSR_INSTANCE`, put the old name in `HSR_CLEANUP_INSTANCES`. The broker does not touch other names by itself, because a second broker, such as a test one, may be running nearby. Do not list the name of a running broker here. Users' files stay in volumes with the old name.
- Two brokers on one host must have different `HSR_INSTANCE` values, otherwise they remove each other's containers.

### File processing for RAG

Open WebUI extracts text and builds embeddings for every file uploaded to a chat, whatever model is selected, and has no setting for a single model. `loader.js` turns this off when the only model selected in the chat is the hsr model or a Workspace model based on it. Nothing changes for other models, knowledge bases and channels.

**How it is connected.** `loader.js` lies on the server in the `hsr` folder; you do not upload it through the Open WebUI interface. `compose.hsr.yaml` passes it to the container:

```yaml
services:
  open-webui:
    volumes:
      - ./hsr/loader.js:/app/build/static/loader.js:ro
```

If you do not use `compose.hsr.yaml` and moved the settings to your own `docker-compose.yml`, add this line there. Open WebUI reads the file at startup, so restart it after changes:

```bash
docker compose -f docker-compose.yml -f hsr/compose.hsr.yaml up -d
docker compose -f docker-compose.yml -f hsr/compose.hsr.yaml restart open-webui
```

**How to check it.** Open `https://your-open-webui/static/loader.js`: you should see the code of the script. An empty page means that the file is not connected. Then reload the chat page with Ctrl+F5 and attach a file: in the developer tools (F12 → Network) the address of the upload request must end with `process=false`.

**Good to know:**

- If you switch a chat from hsr to an ordinary model, it will not see the contents of files uploaded earlier: attach them again.
- The list of allowed extensions in Open WebUI does not apply to files for hsr, because it is checked during processing. The size limit does apply.
- The script relies on the page structure of Open WebUI 0.12.5. After updating Open WebUI, check it with the command from "Testing" with `--browser`. If the page has changed, files are simply processed as before.
- To turn processing back on, remove the line with `loader.js` from `compose.hsr.yaml`. If you already have a `loader.js` of your own, merge the two files.

### Audio and video

The model can transcribe a recording and build a document from it, for example: "Turn this video into a Word guide with screenshots". Speech needs a server with an OpenAI-compatible `/v1/audio/transcriptions` address (Whisper and similar). It has its own address, key and model, which are not connected with the chat settings:

```bash
HSR_STT_BASE_URL=https://speech.example.com/v1   # ends in /v1, without /audio/transcriptions
HSR_STT_MODEL=whisper-large-v3
HSR_STT_API_KEY=                                 # if the server needs a key
# HSR_STT_CA_FILE=./speech-ca.pem                # if it has a certificate of a private CA
```

- If this is the same server as for the chat, repeat the address and the key. They are not filled in automatically, so that the chat key cannot go to another server.
- Without these settings there is no transcription, but the model can still take frames from a video.
- Only sound goes to the transcription server, in parts of up to 5 minutes. The key stays with the broker.
- It is better if the server returns timestamps (`response_format=verbose_json`). If it does not, the sound is split into parts of up to 30 seconds and the text is matched to frames approximately.
- Videos are often larger than other files: check `HSR_MAX_FILE_MB`, `HSR_WORKSPACE_MB` and the limits of Open WebUI and the reverse proxy. If `HSR_RUN_SECONDS` is set in `.env`, it may be too short for long recordings.
- The model looks at frames to choose screenshots, so the chat model must accept images. Every frame is a separate call out of `HSR_MAX_MODEL_CALLS_PER_RUN`.
- Supported formats: MP4, MOV, MKV, WebM, AVI, WMV, FLV, MPEG, MP3, M4A, WAV, OGG, FLAC and AMR.

### Open WebUI knowledge bases

The agent can search knowledge bases and read their documents, for example: "Draft an order using the template from the HR knowledge base". The documents it finds are shown as sources under the answer.

- **Access.** Open WebUI itself runs the tools on behalf of the person who writes in the chat, so only the knowledge bases available to them are visible. The user's token does not get into the sandbox.
- **Read-only.** The agent cannot create or change knowledge bases. The list of tools is in the function setting `webui_tools` (**Admin Panel → Functions → gear icon**); an empty value turns the access off.
- **Which knowledge bases are visible.** If knowledge bases are attached to the model in **Workspace → Models**, only they are searched. Otherwise all those the user has access to are available.
- **Several wordings at once.** In Python the agent has `kb_search` (up to 8 queries together: synonyms, another language, exact numbers and codes; the results are merged without repeats) and `kb_read` (only the places of a long document that have the wanted words, in any form). They call the same Open WebUI tools, so the access rights and the `webui_tools` list apply to them too. The exact search needs `grep_knowledge_files`. It needs hsr image 0.7.83 or later.
- **Original files.** `save_knowledge_file` (`kb_save` in Python) copies the file itself from a knowledge base into `uploads/` of the workspace: to fill in a Word template, calculate with an Excel table or look at a drawing. The tool comes together with `view_knowledge_file` and checks the same rights: Open WebUI gives the file on behalf of the user. The document in the knowledge base does not change. `HSR_MAX_FILE_MB` and `HSR_WORKSPACE_MB` apply. It needs function 0.9.0 and broker 0.7.83 or later.
- **Search quality** is set by Open WebUI itself: chunk size, the embedding model and hybrid search with a reranker in **Admin Panel → Settings → Documents**.
- **Folders.** In a chat inside an Open WebUI folder the agent gets the system prompt of the folder and searches only the knowledge bases attached to it (and to the model, if there are any).
- **What must be enabled** for the hsr model in Open WebUI: the **Builtin Tools** capability with the knowledge category, and **Native** function calling. This is the default.
- It works only in a chat in the browser: Open WebUI does not provide built-in tools to requests through its API.
- The fragments found go to the model provider, just like the contents of files.

### External MCP servers

The agent calls tools of the MCP servers connected to Open WebUI.

1. An administrator adds the server in **Admin Panel → Settings → External Tools** (type **MCP**) and gives access to the users or groups that need it.
2. The user turns the server on in the chat with the **+** button (tools), or an administrator attaches it to the hsr model in **Workspace → Models**.

- **Access and keys.** Open WebUI itself connects to the server on behalf of the person who writes in the chat. The sandbox gets neither the address of the server nor the keys.
- **Permission.** Before every call the user sees the name of the tool and its parameters and chooses: "Allow once", "Allow this tool until the end of the answer" or "Decline". A call with no answer within 4 minutes is declined.
- **Without asking.** List the tools that do not change or send anything in the function setting `mcp_without_asking` (**Admin Panel → Functions → gear icon**), for example `wiki_*, crm_search`; `*` stands for any part of a name. The list is empty by default, and the agent asks about every call. A name consists of the server ID and the tool name: `crm_search`.
- **Which tools are available.** The setting `mcp_tools`, all (`*`) by default; an empty value turns MCP servers off for the agent.
- The agent gets only text from the answers of a server; images and sound are not passed on. The agent gets at most 128 Open WebUI tools in total.
- For requests through the API there is no one to ask, so only the tools in `mcp_without_asking` work.
- Python tools from **Workspace → Tools** and OpenAPI servers are not available to the agent yet.

### Other built-in tools

You can add other built-in Open WebUI tools to `webui_tools` by name, but the agent does not ask the user before calling them. Do not add tools that change data or send it out: text inside a document can push the model to an unwanted action.

### Private CA certificate

If the certificate of the API server was issued by an internal certificate authority, put the certificate of that authority next to `docker-compose.yml` and name it in `.env`:

```bash
HSR_UPSTREAM_CA_FILE=./corp-ca.pem
```

- The file can be PEM (several certificates in one file are fine) or DER. It must hold the certificate of the authority (the root, with intermediates if needed), not of the server itself; no private key is needed.
- The file must belong to root or be readable by everyone: `chmod 644`.
- Public authorities stay trusted, and the server name and expiry date are still checked.
- After replacing the file, recreate the broker: `docker compose … up -d --force-recreate hsr-broker`. If the file cannot be read or has no certificate in it, the broker does not start and logs the reason. If the path is wrong, Docker may create an empty folder there: delete it.
- The setting applies only to the broker's requests to the model provider.

### Traces in Langfuse

The broker can send traces to [Langfuse](https://langfuse.com): what the agent did, how long it took and where it broke. This is off by default. Langfuse 3.22.0 or newer is needed.

```bash
HSR_LANGFUSE_BASE_URL=https://langfuse.example.com
HSR_LANGFUSE_PUBLIC_KEY=pk-lf-...
HSR_LANGFUSE_SECRET_KEY=sk-lf-...
# HSR_LANGFUSE_PROJECT_ID=              # usually not needed; only for Langfuse 4, if you have no public key (pk-lf-...)
# HSR_LANGFUSE_CA_FILE=./corp-ca.pem    # if Langfuse has a private certificate
# HSR_LANGFUSE_CONTENT=on               # send the texts as well, see below
```

One request of a user is one trace, one chat is one session. A trace shows every model request (time, tokens, `finish_reason`, errors), every tool call and the outcome. The user is named by the same anonymous identifier as in the broker log (`user`).

- **Without `HSR_LANGFUSE_CONTENT`** only numbers, the names of tools and models and the texts of errors are sent. There are no questions, answers, file names or tool arguments in the traces.
- **With `HSR_LANGFUSE_CONTENT=on`** questions, answers, tool arguments and what the tools returned to the model are sent, so pieces of the users' documents too. Long texts are cut. Turn it on only if everybody with access to the Langfuse project may see these documents.
- Pictures and sound are never sent.
- If Langfuse is not reachable, the agent works as usual: traces wait in memory, and what cannot be sent is lost with a `langfuse:` warning in the log.
- The Langfuse keys stay in the broker, like the provider key, and never get into the containers.

### Broker on a separate host

The broker and the `hsr` containers can run on a different host from Open WebUI: the function talks to the broker over HTTP and needs no shared disks or Docker network. This is safer, because the broker has root rights on its host. The `hsr` containers always run on the host of the broker.

**On the broker host**, copy this directory as `hsr/`, create `.env` with the same variables as in a normal installation, and put the certificate of the proxy in `tls/`. Create two files next to them.

`docker-compose.yml`:

```yaml
services:
  hsr-broker:
    extends:
      file: hsr/compose.hsr.yaml
      service: hsr-broker
  proxy:
    image: nginx:1.29-alpine
    restart: unless-stopped
    depends_on: [hsr-broker]
    ports: ["443:443"]
    volumes:
      - ./nginx.conf:/etc/nginx/conf.d/default.conf:ro
      - ./tls:/etc/nginx/tls:ro
```

`nginx.conf`:

```nginx
server {
    listen 443 ssl;
    server_name hsr-broker.example.local;
    ssl_certificate     /etc/nginx/tls/server.pem;
    ssl_certificate_key /etc/nginx/tls/server.key;

    client_max_body_size 110m;       # a little more than HSR_MAX_FILE_MB
    location / {
        proxy_pass http://hsr-broker:8080;
        proxy_http_version 1.1;
        proxy_buffering off;         # otherwise the answer does not appear gradually
        proxy_request_buffering off;
        proxy_read_timeout 600s;
        proxy_send_timeout 600s;
    }
}
```

Open port 443 in the firewall only for the Open WebUI host. Do not publish port 8080 of the broker: it is not encrypted.

**On the Open WebUI host** you do not need `compose.hsr.yaml`. Copy `hsr/loader.js` and add this to your Compose file:

```yaml
services:
  open-webui:
    environment:
      HSR_BROKER_URL: https://hsr-broker.example.local
      HSR_BROKER_SECRET: ${HSR_BROKER_SECRET:?set HSR_BROKER_SECRET in .env}
      # Only for a certificate of a private CA, see below.
      SSL_CERT_FILE: /etc/ssl/corp/ca-bundle.pem
    volumes:
      - ./hsr/loader.js:/app/build/static/loader.js:ro
      - ./ca-bundle.pem:/etc/ssl/corp/ca-bundle.pem:ro
```

- `HSR_BROKER_URL` may be any `http` or `https` address, with a port and a path if needed, for example `https://hsr-broker.example.local/test/broker/v1`. It works with and without `/v1` at the end. The proxy may pass the path on or take it off; for nginx use `location /test/broker/ { … }` with the same settings.
- `HSR_BROKER_SECRET` is the same on both hosts.
- The clocks of the hosts must be synchronized: a pass to the broker is valid for 60 seconds.
- The broker host needs access to the model, and the Open WebUI host needs access to the MCP servers.

**Which certificates HTTPS is checked against.** The function uses the system certificates of the Open WebUI container (`/etc/ssl/certs`). The name in `HSR_BROKER_URL` must match the name in the certificate of the proxy, and the check cannot be turned off.

- A certificate of a public authority, such as Let's Encrypt, works right away: remove the lines with `SSL_CERT_FILE` and `ca-bundle.pem`.
- For a private authority, set `SSL_CERT_FILE`. The variable affects the whole Open WebUI, so put the public certificates and your own into one file:

  ```bash
  docker compose exec -T open-webui cat /etc/ssl/certs/ca-certificates.crt > ca-bundle.pem
  cat corp-ca.pem >> ca-bundle.pem
  ```

  Update the file together with the Open WebUI image.
- `HSR_UPSTREAM_CA_FILE` does not help here: it is for the connection between the broker and the model server.

## Security

- **The broker has access to Docker, and that means root on the host.** Do not publish its port (for another host, only through a proxy with HTTPS, see "Broker on a separate host") and do not connect unrelated services to its network.
- The broker identifies the user only by a signed token (60 seconds). The secret is in the environment of Open WebUI, so functions and tools of Open WebUI can read it: only administrators should be allowed to add them.
- The user's container has no root and no capabilities, a read-only root file system, and its own internal network from which only the broker can be reached. Isolation from the services of the host itself needs Docker 28 or later; on an older version the broker logs a warning.
- All containers share the kernel of the host. If you cannot trust your users, install gVisor.
- The contents of files go to the model provider, just like the text of the chat.
- The workspace quota is checked every 5 seconds and not by the file system, so it can be exceeded within that time.
- Copies of the results are also stored in Open WebUI. `/delete` and `/clear` do not affect them.

## Troubleshooting

Look at the log first: `docker compose -f docker-compose.yml -f hsr/compose.hsr.yaml logs --tail 100 hsr-broker`.

| What you see | What to check |
|---|---|
| "The function is not configured: HSR_BROKER_SECRET is not set" | Open WebUI was started without `-f hsr/compose.hsr.yaml`, or the secret is shorter than 32 characters |
| "The file service is unavailable" | the broker is not running; the reason is at the end of its log |
| "The model or a tool returned an error" | the line `run failed` in the log: `401` means a wrong provider key, `502` means no connection to the provider |
| `CERTIFICATE_VERIFY_FAILED` in the log | you need `HSR_UPSTREAM_CA_FILE` |
| "All places are taken" | raise `HSR_MAX_CONTAINERS` if the host has memory |
| The model does not transcribe a recording | `HSR_STT_BASE_URL` and `HSR_STT_MODEL` are set and the containers have been recreated; the line `speech-to-text server` in the log is the answer of the server |
| "The model server is overloaded: request limit exceeded" | the provider has been answering 429 for more than a minute; its answer is in the broker log, in the line `model server: HTTP 429`. Raise the request and token limits at the provider: one task with files takes dozens of calls |
| "The model's answers were cut off several times" | the answers are longer than the model server allows; the reason is in the broker log, in the line `run failed` with `finish_reason: length`. Raise the output limit at the provider (`max_tokens`, with vLLM also `--max-model-len`) |
| "The workspace is full" | delete what you do not need: `/files`, `/delete`, `/clear` |
| "In a temporary chat Open WebUI does not pass the file itself" | open a regular chat and attach the file there |
| `CERTIFICATE_VERIFY_FAILED` when connecting to the broker over HTTPS | `SSL_CERT_FILE` of the Open WebUI container, see "Broker on a separate host" |
| "Your previous request is still running" | the user already has an agent running, perhaps in another chat: wait for the answer or press Stop there |
| There are no traces in Langfuse | the line `traces go to` at the start of the broker shows the address; the lines `langfuse:` in the log are the answer of the server: `401` means wrong keys, `404` a Langfuse older than 3.22.0 or a wrong address |
| The agent does not see the tools of an MCP server | the function is updated to 0.7.0 or later; the server is turned on in this chat (the **+** button); `mcp_tools` is not empty; the user has access to the server |
| The agent does not see knowledge bases | the function is updated to 0.6.0 or later; `webui_tools` is not empty; the model has Builtin Tools and Native function calling enabled; the user has access to the knowledge base |
| Files for hsr are still processed for RAG | `/static/loader.js` opens and is not empty; the ID of the function is in `MODELS` in `loader.js`; Open WebUI has been restarted; the page has been reloaded with Ctrl+F5; only the hsr model is selected |

## Limitations

- One broker per Docker host. Restarting the broker interrupts the requests that are running; files are kept.
- In a temporary chat Open WebUI passes only the text of a file, not the file itself; the function asks the user to open a regular chat.
- The text of the answer appears as it is generated if the `hsr` image is newer than `v0.7.60`; with an older image the answer arrives as a whole.
- Workspaces are stored indefinitely and are not deleted automatically, even after the user is deleted.
- A deleted attachment appears again if you continue the chat it is attached to.
- To list the workspaces: `docker volume ls --filter label=hsr-broker.workspace=hsr`. Include them in your backups.
- You can delete a user's files for them (for example, after they leave the company) by their `id` in Open WebUI; `hsr` here is the value of `HSR_INSTANCE`. If the volume is in use, wait until the idle container is removed:

  ```bash
  docker volume rm "hsr-ws-$(printf 'hsr\0%s' "$USER_ID" | sha256sum | cut -c1-32)"
  ```
- The terminal (`subprocess`) and internet access (`http_request`, `requests`, web search) are turned off in the sandbox.
- The broker does not watch the disk space of the host: allow up to `HSR_WORKSPACE_MB` per user and keep an eye on the disk.
- RustPython has no `pandas`, `numpy` or `openpyxl`; Excel, Word, PowerPoint and PDF files are handled by built-in `hsr` functions. From DWG and DXF drawings the agent reads texts, dimensions, tables, layers and block attributes; labels can be replaced, for example with a translation. The agent does not change lines and shapes.
- The agent creates PDF files, joins them and writes over existing pages, for example a translation of labels. The old text is painted over but stays inside the file, so do not hide confidential data this way. The built-in font covers Latin, Cyrillic and Greek; for other scripts attach a `.ttf` file.
- Outlook `.msg` letters and `.eml` files are read together with their attachments.

## Testing

The end-to-end test starts a temporary Open WebUI with synthetic keys and removes everything afterwards. GitHub runs its first form in the `Docker` workflow:

```bash
python3 -m compat.openwebui_e2e --hsr-image hermes-rs:embedded
python3 -m compat.openwebui_e2e --hsr-image hermes-rs:embedded --browser   # the chat page in Chromium
```
