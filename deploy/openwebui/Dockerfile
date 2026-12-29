FROM python:3.13-slim
WORKDIR /app
COPY requirements.txt .
RUN pip install --no-cache-dir -r requirements.txt
COPY broker.py traces.py ./
# Runs as root without capabilities: it needs only the root-owned Docker socket.
CMD ["python", "-u", "broker.py"]
