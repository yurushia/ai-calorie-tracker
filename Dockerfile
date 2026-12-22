FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev gcc
WORKDIR /src
COPY . .
RUN cargo build --release --locked && mkdir /data

FROM scratch
COPY --from=build /src/target/release/sg-calorie-tracker /app
COPY --from=build --chown=10001:10001 /data /data
USER 10001:10001
ENV DB_PATH=/data/meals.db
EXPOSE 28417
CMD ["/app"]
