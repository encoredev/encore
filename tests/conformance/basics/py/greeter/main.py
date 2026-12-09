"""The greeter service, internal to the app: greets with its own secret."""

from fastapi import FastAPI

import encore
from encore.secrets import Secret

greeting = Secret[str](
    "Greeting", description="The greeting greeter opens with, such as Hello."
)

app = FastAPI()


@app.get("/greet/{name}")
async def greet(name: str) -> dict[str, str]:
    return {"greeting": f"{greeting.value}, {name}!"}


if __name__ == "__main__":
    encore.run(app)
