FROM python:3.11-slim
WORKDIR /app
COPY requirements-temporal.txt .
RUN pip install --no-cache-dir -r requirements-temporal.txt
RUN useradd --create-home --uid 10001 proof
COPY engine.py adapters.py cli.py temporal_worker.py test_engine.py temporal_smoke.py ./
USER proof
# Safe default: offline unit tests. No hosted API or real dispatch.
CMD ["python", "-m", "unittest", "-v"]
